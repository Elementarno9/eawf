use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use eawf_hook::rules::{RuleId, Tier};
use eawf_model::run::RunBinding;

use super::host::Host;
use super::rules::{
    EgressDecision, EgressRules, Grants, HostClass, ResearchQuota, ReviewedBy, Verdict,
};
use super::server::{
    DecisionSink, Dial, Endpoint, HostReview, NotRecorded, Proxy, ProxyHandle, RunEgress, Stream,
};
use crate::activity::{Activity, EgressClass};
use crate::policy::{JailPolicy, Profile};
use crate::provider::Provider;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const ALL_ACTIVITIES: [Activity; 12] = [
    Activity::Research,
    Activity::Plan,
    Activity::Design,
    Activity::Implement,
    Activity::Test,
    Activity::Review,
    Activity::Integrate,
    Activity::Commit,
    Activity::Release,
    Activity::Deploy,
    Activity::Operate,
    Activity::None,
];

const ALL_PROFILES: [Profile; 3] = [Profile::Strict, Profile::Standard, Profile::Trusting];

/// Grants every host it is asked about.
struct GrantAll;

impl Grants for GrantAll {
    fn is_granted(&self, _host: &Host, _port: u16) -> bool {
        true
    }
}

/// Grants exactly the hosts it holds.
struct GrantHosts(Vec<Host>);

impl Grants for GrantHosts {
    fn is_granted(&self, host: &Host, _port: u16) -> bool {
        self.0.contains(host)
    }
}

/// Keeps every decision it receives.
#[derive(Default)]
struct Recorder(Mutex<Vec<EgressDecision>>);

impl DecisionSink for Recorder {
    fn record(&self, decision: EgressDecision) -> Result<(), NotRecorded> {
        if let Ok(mut decisions) = self.0.lock() {
            decisions.push(decision);
        }
        Ok(())
    }
}

fn host(raw: &str) -> Host {
    Host::parse(raw).unwrap()
}

fn rules(activity: Activity, profile: Profile, origin: Option<&str>) -> EgressRules {
    let policy = JailPolicy::compile(profile, activity, &RunBinding::Helper);
    EgressRules::new(&policy, Provider::Claude, origin.map(host))
}

fn decide(rules: &EgressRules, raw: &str, grants: &dyn Grants) -> EgressDecision {
    rules
        .decide(&host(raw), 443, grants, &ResearchQuota::default())
        .unwrap()
}

fn rule_of(decision: &EgressDecision) -> RuleId {
    match &decision.verdict {
        Verdict::Allow(rule) => *rule,
        Verdict::Deny(refusal) => refusal.rule_id,
    }
}

fn denied(decision: &EgressDecision) -> bool {
    matches!(decision.verdict, Verdict::Deny(_))
}

fn scratch() -> std::io::Result<PathBuf> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "eawf-proxy-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn serve(
    rules: EgressRules,
    grants: Arc<dyn Grants>,
    dial: Dial,
) -> Result<(ProxyHandle, Arc<Recorder>, PathBuf), Box<dyn std::error::Error>> {
    serve_reviewed(rules, grants, dial, None)
}

/// [`serve`] with the reviewer `review`.
fn serve_reviewed(
    rules: EgressRules,
    grants: Arc<dyn Grants>,
    dial: Dial,
    review: Option<Arc<dyn HostReview>>,
) -> Result<(ProxyHandle, Arc<Recorder>, PathBuf), Box<dyn std::error::Error>> {
    let dir = scratch()?;
    let proxy = Proxy::bind(&dir.join("proxy.sock"))?;
    let recorder = Arc::new(Recorder::default());
    let sink: Arc<dyn DecisionSink> = recorder.clone();
    let handle = proxy.serve(RunEgress {
        rules,
        grants,
        quota: Arc::default(),
        sink,
        review,
        dial,
    })?;
    Ok((handle, recorder, dir))
}

fn connect(endpoint: &Endpoint, request: &str) -> std::io::Result<Stream> {
    let mut client = endpoint.connect()?;
    client.write_all(request.as_bytes())?;
    Ok(client)
}

fn read_reply(client: &mut Stream) -> std::io::Result<String> {
    let mut reply = Vec::new();
    client.read_to_end(&mut reply)?;
    Ok(String::from_utf8_lossy(&reply).into_owned())
}

/// A loopback upstream that fails the test if anything connects to it.
fn untouched_upstream() -> std::io::Result<(TcpListener, SocketAddr)> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let address = listener.local_addr()?;
    Ok((listener, address))
}

mod reviewed {
    use std::net::SocketAddr;
    use std::sync::{Arc, Mutex};

    use eawf_hook::rules::RuleId;

    use super::{
        Dial, EgressDecision, EgressRules, GrantHosts, Host, HostClass, HostReview, Profile,
        ReviewedBy, TestResult, Verdict, connect, denied, host, read_reply, rule_of, rules,
        serve_reviewed, untouched_upstream,
    };
    use crate::activity::Activity;

    /// Allows every host it is asked for when `allows`, and keeps the hosts.
    struct Asked {
        allows: bool,
        hosts: Mutex<Vec<String>>,
    }

    impl Asked {
        fn new(allows: bool) -> Arc<Self> {
            Arc::new(Self {
                allows,
                hosts: Mutex::default(),
            })
        }
    }

    impl HostReview for Asked {
        fn review(&self, host: &Host, decision: EgressDecision) -> EgressDecision {
            self.hosts.lock().unwrap().push(host.to_string());
            let verdict = if self.allows {
                Verdict::Allow(RuleId::EgressReviewDomain)
            } else {
                decision.verdict
            };
            EgressDecision {
                verdict,
                reviewed_by: Some(ReviewedBy {
                    run: "RUN-00000002".parse().unwrap(),
                    for_run: true,
                }),
                ..decision
            }
        }
    }

    /// Asks a proxy of `rules` and `review` for each host of `hosts`, and
    /// returns the first line of each reply and the decisions recorded.
    fn ask(
        rules: EgressRules,
        dial: Dial,
        review: &Arc<Asked>,
        hosts: &[&str],
    ) -> Result<(Vec<String>, Vec<EgressDecision>), Box<dyn std::error::Error>> {
        let grants = Arc::new(GrantHosts(vec![host("granted.example")]));
        let review: Arc<dyn HostReview> = review.clone();
        let (proxy, recorder, dir) = serve_reviewed(rules, grants, dial, Some(review))?;
        let mut replies = Vec::new();
        for host in hosts {
            let request = format!("CONNECT {host}:443 HTTP/1.1\r\nHost: {host}:443\r\n\r\n");
            let mut client = connect(proxy.endpoint(), &request)?;
            client.shutdown(std::net::Shutdown::Write)?;
            let reply = read_reply(&mut client)?;
            replies.push(reply.lines().next().unwrap_or_default().to_owned());
        }
        proxy.stop();
        std::fs::remove_dir_all(&dir)?;
        let decisions = recorder.0.lock().unwrap().clone();
        Ok((replies, decisions))
    }

    #[test]
    fn a_reviewer_opens_or_shuts_the_host_a_rule_sends_to_it() -> TestResult {
        for (allows, answer) in [(true, "HTTP/1.1 200"), (false, "HTTP/1.1 403")] {
            let upstream = std::net::TcpListener::bind("127.0.0.1:0")?;
            let address = upstream.local_addr()?;
            // The upstream closes each tunnel at once.
            std::thread::spawn(move || upstream.accept().map(drop));
            let review = Asked::new(allows);
            let (replies, decisions) = ask(
                rules(Activity::Implement, Profile::Strict, None),
                Dial::Fixed(address),
                &review,
                &["index.crates.io"],
            )?;
            assert!(replies[0].starts_with(answer), "{replies:?}");
            assert_eq!(*review.hosts.lock().unwrap(), ["index.crates.io"]);
            // The reviewer records its refusals itself.
            assert_eq!(decisions.len(), usize::from(allows), "{decisions:?}");
            assert!(
                decisions
                    .iter()
                    .all(|decision| { !denied(decision) && decision.reviewed_by.is_some() }),
                "{decisions:?}"
            );
        }
        Ok(())
    }

    /// Under these rules every one of the hosts has a refusal or a grant of
    /// its own.
    #[test]
    fn no_other_refusal_reaches_the_reviewer() -> TestResult {
        let (_upstream, address) = untouched_upstream()?;
        let review = Asked::new(true);
        for (profile, activity, hosts) in [
            (
                Profile::Strict,
                Activity::Implement,
                &[
                    "127.0.0.1",
                    "localhost",
                    "origin.example",
                    "docs.rs",
                    "example.org",
                    "not a host",
                ][..],
            ),
            (Profile::Strict, Activity::Review, &["index.crates.io"][..]),
            (Profile::Standard, Activity::Implement, &["example.org"][..]),
        ] {
            let (replies, decisions) = ask(
                rules(activity, profile, Some("origin.example")),
                Dial::Fixed(address),
                &review,
                hosts,
            )?;
            assert!(
                replies
                    .iter()
                    .all(|reply| reply.starts_with("HTTP/1.1 403")),
                "{replies:?}"
            );
            assert_eq!(decisions.len(), hosts.len(), "{decisions:?}");
        }
        assert_eq!(*review.hosts.lock().unwrap(), [""; 0]);
        Ok(())
    }

    #[test]
    fn an_allowed_host_that_resolves_only_to_local_addresses_stays_shut() -> TestResult {
        let review = Asked::new(true);
        let resolve = |_: &str, port: u16| Ok(vec![SocketAddr::from(([127, 0, 0, 1], port))]);
        let (replies, decisions) = ask(
            rules(Activity::Implement, Profile::Strict, None),
            Dial::System(resolve),
            &review,
            &["index.crates.io"],
        )?;
        assert!(replies[0].starts_with("HTTP/1.1 403"), "{replies:?}");
        assert_eq!(review.hosts.lock().unwrap().len(), 1);
        assert_eq!(decisions.len(), 1, "{decisions:?}");
        assert_eq!(rule_of(&decisions[0]), RuleId::EgressLocal);
        assert_eq!(decisions[0].target_class, Some(HostClass::Local));
        assert_eq!(decisions[0].reviewed_by, None, "no reviewer refused it");
        Ok(())
    }
}

mod unrecorded_allow {
    use std::io::{ErrorKind, Read as _};
    use std::net::{SocketAddr, TcpListener};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use eawf_hook::rules::RuleId;

    use super::{
        DecisionSink, Dial, EgressDecision, EgressRules, GrantHosts, Host, HostReview, NotRecorded,
        Profile, Proxy, RunEgress, TestResult, Verdict, connect, denied, host, rules, scratch,
        untouched_upstream,
    };
    use crate::activity::Activity;

    /// Keeps every decision, and records it only when `records`. Each finds
    /// nothing connected to `upstream` yet.
    struct Sink {
        records: bool,
        upstream: Arc<TcpListener>,
        decisions: Mutex<Vec<EgressDecision>>,
    }

    impl DecisionSink for Sink {
        fn record(&self, decision: EgressDecision) -> Result<(), NotRecorded> {
            assert!(untouched(&self.upstream), "dialled before the row stands");
            self.decisions.lock().unwrap().push(decision);
            if self.records {
                Ok(())
            } else {
                Err(NotRecorded)
            }
        }
    }

    /// Whether nothing connected to `upstream`.
    fn untouched(upstream: &TcpListener) -> bool {
        matches!(upstream.accept(), Err(error) if error.kind() == ErrorKind::WouldBlock)
    }

    /// Allows every host it is asked for.
    struct Allowing;

    impl HostReview for Allowing {
        fn review(&self, _host: &Host, decision: EgressDecision) -> EgressDecision {
            EgressDecision {
                verdict: Verdict::Allow(RuleId::EgressReviewDomain),
                ..decision
            }
        }
    }

    /// The reply, the decisions the sink got and the upstream.
    type Outcome = (String, Vec<EgressDecision>, Arc<TcpListener>);

    /// Asks a proxy of `rules`, whose sink records only when `records`, for
    /// `to`, dialling as `dial` says for the upstream's address.
    ///
    /// Returns the reply, the decisions the sink got and the upstream, which
    /// is not accepted from.
    fn ask(
        rules: EgressRules,
        records: bool,
        dial: fn(SocketAddr) -> Dial,
        to: &str,
    ) -> Result<Outcome, Box<dyn std::error::Error>> {
        let (upstream, address) = untouched_upstream()?;
        // Shared, not cloned: on Windows a clone waits in accept.
        let upstream = Arc::new(upstream);
        let sink = Arc::new(Sink {
            records,
            upstream: Arc::clone(&upstream),
            decisions: Mutex::default(),
        });
        let dir = scratch()?;
        let proxy = Proxy::bind(&dir.join("proxy.sock"))?.serve(RunEgress {
            rules,
            grants: Arc::new(GrantHosts(vec![host("granted.example")])),
            quota: Arc::default(),
            sink: sink.clone(),
            review: Some(Arc::new(Allowing)),
            dial: dial(address),
        })?;
        let mut client = connect(
            proxy.endpoint(),
            &format!("CONNECT {to}:443 HTTP/1.1\r\n\r\n"),
        )?;
        client.shutdown(std::net::Shutdown::Write)?;
        client.set_read_timeout(Some(Duration::from_secs(5)))?;
        // The reply ends with its body, and that of an open tunnel, which
        // stays open, with its head.
        let mut reply = Vec::new();
        let mut byte = [0_u8; 1];
        while !reply.ends_with(b" 200 Connection Established\r\n\r\n")
            && matches!(client.read(&mut byte), Ok(1))
        {
            reply.push(byte[0]);
        }
        let reply = String::from_utf8_lossy(&reply).into_owned();
        proxy.stop();
        std::fs::remove_dir_all(&dir)?;
        let decisions = sink.decisions.lock().unwrap().clone();
        Ok((reply, decisions, upstream))
    }

    #[test]
    fn is_refused_and_opens_no_connection_whoever_allowed_it() -> TestResult {
        let worker = |profile| rules(Activity::Implement, profile, None);
        for (rules, to, rule) in [
            (
                worker(Profile::Standard),
                "api.anthropic.com",
                "egress.allow_list",
            ),
            (
                worker(Profile::Standard),
                "granted.example",
                "egress.allow_list",
            ),
            (
                worker(Profile::Strict),
                "index.crates.io",
                "egress.review_domain",
            ),
            (
                rules(Activity::Research, Profile::Standard, None),
                "example.org",
                "egress.research_quota",
            ),
            (
                rules(Activity::Review, Profile::Standard, None),
                "api.anthropic.com",
                "egress.allow_list",
            ),
            (
                EgressRules::gate(Profile::Standard, None),
                "index.crates.io",
                "egress.allow_list",
            ),
        ] {
            let (reply, decisions, upstream) = ask(rules, false, Dial::Fixed, to)?;
            let (head, body) = reply.split_once("\r\n\r\n").ok_or("no end of head")?;
            assert!(head.starts_with("HTTP/1.1 403 Forbidden\r\n"), "{reply}");
            assert!(
                head.contains(&format!("\r\nX-Eawf-Denial: {rule} host={to}\r\n")),
                "{reply}"
            );
            assert!(
                head.contains(&format!("\r\nContent-Length: {}\r\n", body.len())),
                "{reply}"
            );
            assert!(body.contains("could not be recorded"), "{reply}");
            assert!(untouched(&upstream), "{to}: the proxy connected");
            assert_eq!(decisions.len(), 1, "{decisions:?}");
            assert!(!denied(&decisions[0]), "{decisions:?}");
        }
        Ok(())
    }

    /// The refusal wins over the 502 of a host that cannot be reached.
    #[test]
    fn of_a_host_that_does_not_resolve_is_refused_too() -> TestResult {
        let (reply, decisions, _) = ask(
            rules(Activity::Implement, Profile::Standard, None),
            false,
            |_| Dial::System(|_, _| Err(ErrorKind::NotFound.into())),
            "api.anthropic.com",
        )?;
        assert!(reply.starts_with("HTTP/1.1 403 "), "{reply}");
        assert_eq!(decisions.len(), 1, "{decisions:?}");
        Ok(())
    }

    #[test]
    fn has_a_recorded_twin_that_connects_only_after_its_row() -> TestResult {
        let (reply, decisions, upstream) = ask(
            rules(Activity::Implement, Profile::Standard, None),
            true,
            Dial::Fixed,
            "api.anthropic.com",
        )?;
        assert!(reply.starts_with("HTTP/1.1 200 "), "{reply}");
        assert_eq!(decisions.len(), 1, "{decisions:?}");
        assert!(!untouched(&upstream), "the recorded allow connects");
        Ok(())
    }

    #[test]
    fn changes_nothing_for_a_denied_host() -> TestResult {
        let local = |_| Dial::System(|_, port| Ok(vec![SocketAddr::from(([127, 0, 0, 1], port))]));
        for (dial, to, rule) in [
            (
                Dial::Fixed as fn(SocketAddr) -> Dial,
                "example.org",
                "egress.default_deny",
            ),
            (local, "api.anthropic.com", RuleId::EgressLocal.row().id),
        ] {
            let (reply, decisions, upstream) = ask(
                rules(Activity::Implement, Profile::Standard, None),
                false,
                dial,
                to,
            )?;
            assert_eq!(
                reply,
                format!(
                    "HTTP/1.1 403 Forbidden\r\nX-Eawf-Denial: {rule} host={to}\r\n\
                     Content-Length: 0\r\nConnection: close\r\n\r\n"
                )
            );
            assert!(untouched(&upstream), "{to}");
            assert_eq!(decisions.len(), 1, "{decisions:?}");
            assert!(denied(&decisions[0]), "{decisions:?}");
        }
        Ok(())
    }
}

mod canonical_host {
    use super::Host;

    #[test]
    fn lower_cases_and_drops_one_trailing_dot() {
        assert_eq!(
            Host::parse("Docs.Example.COM."),
            Some(Host::Name("docs.example.com".to_owned()))
        );
        assert_eq!(Host::parse("example.com.."), None);
    }

    #[test]
    fn refuses_bytes_outside_the_dns_set() {
        for raw in [
            "attacker.example\0.google.com",
            "a b.com",
            "under_score.com",
            "tab\t.com",
            "caf\u{e9}.com",
            "slash/.com",
            "",
            ".",
        ] {
            assert_eq!(Host::parse(raw), None, "{raw:?}");
        }
    }

    #[test]
    fn refuses_empty_long_and_hyphen_edged_labels() {
        let label_63 = "a".repeat(63);
        assert!(Host::parse(&format!("{label_63}.com")).is_some());
        assert_eq!(Host::parse(&format!("a{label_63}.com")), None);
        let name_253 = format!("{}.{}.com", vec![label_63; 3].join("."), "a".repeat(57));
        assert_eq!(name_253.len(), 253);
        assert!(Host::parse(&name_253).is_some());
        assert_eq!(Host::parse(&format!("a{name_253}")), None);
        for raw in ["a..com", ".a.com", "-a.com", "a-.com"] {
            assert_eq!(Host::parse(raw), None, "{raw}");
        }
    }

    #[test]
    fn refuses_numeric_forms_the_resolver_reads_as_ipv4() {
        for raw in [
            "127.1",
            "2130706433",
            "0x7f.0.0.1",
            "0x7f000001",
            "010.0.0.1", // eawf: allow-leak
            "1.2.3.4.5",
        ] {
            assert_eq!(Host::parse(raw), None, "{raw}");
        }
    }

    #[test]
    fn reads_dotted_quads_and_bracketed_ipv6_as_addresses() {
        assert_eq!(
            Host::parse("10.0.0.1"), // eawf: allow-leak
            Some(Host::Ip([10, 0, 0, 1].into()))
        );
        assert!(matches!(Host::parse("[::1]"), Some(Host::Ip(ip)) if ip.is_loopback()));
        for raw in ["::1", "[::1", "[fe80::1%eth0]", "[example.com]"] {
            assert_eq!(Host::parse(raw), None, "{raw}");
        }
    }
}

mod proxy_host_classes {
    use std::net::Ipv4Addr;

    use super::{
        ALL_ACTIVITIES, ALL_PROFILES, Activity, EgressClass, GrantAll, GrantHosts, HostClass,
        Profile, RuleId, Tier, Verdict, decide, denied, host, rule_of, rules,
    };

    const LOCAL_HOSTS: [&str; 17] = [
        "127.0.0.1",
        "127.8.9.10",
        "0.0.0.0",
        "10.1.2.3",                 // eawf: allow-leak
        "172.16.0.1",               // eawf: allow-leak
        "172.31.255.255",           // eawf: allow-leak
        "192.168.1.1",              // eawf: allow-leak
        "169.254.169.254",          // eawf: allow-leak
        "169.254.170.2",            // eawf: allow-leak
        "100.100.100.200",          // eawf: allow-leak
        "metadata.google.internal", // eawf: allow-leak
        "localhost",
        "app.localhost",
        "[::1]",
        "[fe80::1]",
        "[fd00:ec2::254]",
        "[::ffff:127.0.0.1]",
    ];

    /// The special-purpose IPv4 ranges and the IPv6 forms that embed or
    /// translate an IPv4 address, built from octets and segments so the
    /// source holds no public address literal.
    fn special_hosts() -> Vec<String> {
        let mut hosts: Vec<String> = [
            Ipv4Addr::new(192, 0, 0, 8),
            Ipv4Addr::new(198, 18, 0, 1),
            Ipv4Addr::new(198, 19, 255, 254),
            Ipv4Addr::new(240, 0, 0, 1),
            Ipv4Addr::new(255, 255, 255, 254),
        ]
        .iter()
        .map(Ipv4Addr::to_string)
        .collect();
        let nat64 = |v4: Ipv4Addr| v4.to_ipv6_compatible().segments();
        let loopback = nat64(Ipv4Addr::LOCALHOST);
        let metadata = nat64(Ipv4Addr::new(169, 254, 169, 254));
        let public = nat64(Ipv4Addr::new(11, 0, 0, 1));
        let v6 = [
            // NAT64 of loopback and of the metadata address.
            [0x64, 0xff9b, 0, 0, 0, 0, loopback[6], loopback[7]],
            [0x64, 0xff9b, 0, 0, 0, 0, metadata[6], metadata[7]],
            // IPv4-compatible forms, of loopback and of a public address.
            loopback,
            public,
            // 6to4 of a public address.
            [0x2002, public[6], public[7], 0, 0, 0, 0, 1],
        ];
        hosts.extend(v6.map(|segments| format!("[{}]", std::net::Ipv6Addr::from(segments))));
        hosts
    }

    #[test]
    fn deny_local_addresses_for_every_activity_profile_and_grant() {
        let special = special_hosts();
        let hosts: Vec<&str> = LOCAL_HOSTS
            .into_iter()
            .chain(special.iter().map(String::as_str))
            .collect();
        for activity in ALL_ACTIVITIES {
            for profile in ALL_PROFILES {
                let rules = rules(activity, profile, Some("github.com"));
                for &raw in &hosts {
                    let decision = decide(&rules, raw, &GrantAll);
                    assert_eq!(rule_of(&decision), RuleId::EgressLocal, "{raw}");
                    assert!(denied(&decision), "{raw}");
                    assert_eq!(decision.target_class, Some(HostClass::Local), "{raw}");
                }
            }
        }
    }

    #[test]
    fn never_open_a_class_to_a_numeric_name_the_resolver_reads_as_ipv4() {
        let rules = rules(Activity::Research, Profile::Trusting, None);
        let numeric = [
            "127.1",
            "127.0.1",
            "2130706433",
            "0x7f000001",
            "0x7f.0.0.1",
            "0177.0.0.1",
            "017700000001",
            "2852039166",
            "0xa9fea9fe",
        ];
        for raw in numeric {
            let outcome = super::Host::parse(raw).map(|host| {
                rules
                    .decide(&host, 443, &GrantAll, &super::ResearchQuota::default())
                    .map(|decision| rule_of(&decision))
            });
            assert!(
                matches!(outcome, None | Some(Ok(RuleId::EgressLocal))),
                "{raw}: {outcome:?}"
            );
        }
    }

    #[test]
    fn keep_public_addresses_next_to_the_local_ranges_out_of_class_local() {
        let rules = rules(Activity::Research, Profile::Trusting, None);
        // Built from octets so the source holds no public address literal.
        let public = [
            Ipv4Addr::new(172, 32, 0, 1).to_string(),
            Ipv4Addr::new(100, 128, 0, 1).to_string(),
            Ipv4Addr::new(11, 0, 0, 1).to_string(),
            Ipv4Addr::new(192, 0, 1, 1).to_string(),
            Ipv4Addr::new(198, 20, 0, 1).to_string(),
            "[2001:db8::1]".to_owned(),
            // NAT64 of a public address is that address.
            "[64:ff9b::b00:1]".to_owned(),
        ];
        for raw in &public {
            let decision = decide(&rules, raw, &GrantHosts(Vec::new()));
            assert_eq!(
                decision.target_class,
                Some(HostClass::Open(EgressClass::Web)),
                "{raw}"
            );
            assert_eq!(
                decision.verdict,
                Verdict::Allow(RuleId::EgressAllowList),
                "{raw}"
            );
        }
    }

    #[test]
    fn deny_the_exact_host_of_origin_before_every_open_class() {
        for activity in ALL_ACTIVITIES {
            for profile in ALL_PROFILES {
                let rules = rules(activity, profile, Some("github.com"));
                for raw in ["github.com", "GitHub.com", "github.com."] {
                    let decision = decide(&rules, raw, &GrantAll);
                    assert_eq!(rule_of(&decision), RuleId::EgressGitRemote, "{raw}");
                    assert!(denied(&decision), "{raw}");
                    assert_eq!(decision.target_class, Some(HostClass::GitRemote));
                }
            }
        }
    }

    #[test]
    fn match_git_remote_never_on_a_subdomain_or_a_parent_of_origin() {
        let research = rules(Activity::Research, Profile::Standard, Some("github.com"));
        for raw in ["api.github.com", "raw.githubusercontent.com"] {
            let decision = decide(&research, raw, &GrantHosts(Vec::new()));
            assert_eq!(
                decision.verdict,
                Verdict::Allow(RuleId::EgressAllowList),
                "{raw}"
            );
            assert_eq!(
                decision.target_class,
                Some(HostClass::Open(EgressClass::Docs))
            );
        }
        let trusting = rules(
            Activity::Research,
            Profile::Trusting,
            Some("git.example.net"),
        );
        for raw in [
            "example.net",
            "sub.git.example.net",
            "git.example.net.evil.org",
        ] {
            let decision = decide(&trusting, raw, &GrantHosts(Vec::new()));
            assert_eq!(
                decision.verdict,
                Verdict::Allow(RuleId::EgressAllowList),
                "{raw}"
            );
            assert_eq!(
                decision.target_class,
                Some(HostClass::Open(EgressClass::Web)),
                "{raw}"
            );
        }
    }

    #[test]
    fn default_deny_a_host_in_no_open_class() {
        let cases = [
            (Activity::Implement, "example.org", EgressClass::Web),
            (Activity::Implement, "docs.rs", EgressClass::Docs),
            (Activity::Review, "pypi.org", EgressClass::Registry),
            (Activity::Review, "example.org", EgressClass::Web),
            (Activity::Plan, "crates.io", EgressClass::Registry),
            (Activity::None, "docs.rs", EgressClass::Docs),
        ];
        for (activity, raw, class) in cases {
            let decision = decide(
                &rules(activity, Profile::Standard, None),
                raw,
                &GrantHosts(Vec::new()),
            );
            assert_eq!(rule_of(&decision), RuleId::EgressDefaultDeny, "{raw}");
            assert!(denied(&decision), "{raw}");
            assert_eq!(decision.target_class, Some(HostClass::Open(class)), "{raw}");
        }
    }

    #[test]
    fn allow_a_host_in_a_class_the_activity_opens() {
        let cases = [
            (Activity::Review, "api.anthropic.com", EgressClass::Provider),
            (Activity::None, "platform.claude.com", EgressClass::Provider),
            (Activity::Implement, "crates.io", EgressClass::Registry),
            (
                Activity::Test,
                "files.pythonhosted.org",
                EgressClass::Registry,
            ),
            (Activity::Research, "docs.rs", EgressClass::Docs),
            (Activity::Design, "developer.mozilla.org", EgressClass::Docs),
        ];
        for (activity, raw, class) in cases {
            let decision = decide(
                &rules(activity, Profile::Standard, None),
                raw,
                &GrantHosts(Vec::new()),
            );
            assert_eq!(
                decision.verdict,
                Verdict::Allow(RuleId::EgressAllowList),
                "{raw}"
            );
            assert_eq!(decision.target_class, Some(HostClass::Open(class)), "{raw}");
        }
    }

    #[test]
    fn match_docs_domains_on_label_boundaries_only() {
        let rules = rules(Activity::Plan, Profile::Standard, None);
        let decision = decide(&rules, "notdocs.rs", &GrantHosts(Vec::new()));
        assert_eq!(rule_of(&decision), RuleId::EgressDefaultDeny);
        assert_eq!(
            decision.target_class,
            Some(HostClass::Open(EgressClass::Web))
        );
    }

    #[test]
    fn open_the_provider_class_to_the_runs_own_provider_only() {
        let policy = super::JailPolicy::compile(
            Profile::Standard,
            Activity::Review,
            &super::RunBinding::Helper,
        );
        let codex = super::EgressRules::new(&policy, super::Provider::Codex, None);
        assert_eq!(
            decide(&codex, "chatgpt.com", &GrantHosts(Vec::new())).verdict,
            Verdict::Allow(RuleId::EgressAllowList)
        );
        let decision = decide(&codex, "api.anthropic.com", &GrantHosts(Vec::new()));
        assert_eq!(rule_of(&decision), RuleId::EgressDefaultDeny);
    }

    #[test]
    fn allow_a_granted_host_only_where_the_activity_opens_granted() {
        let grants = GrantHosts(vec![host("example.org")]);
        let implement = rules(Activity::Implement, Profile::Standard, None);
        let decision = decide(&implement, "example.org", &grants);
        assert_eq!(decision.verdict, Verdict::Allow(RuleId::EgressAllowList));
        assert_eq!(
            decision.target_class,
            Some(HostClass::Open(EgressClass::Granted))
        );
        let other = decide(&implement, "example.com", &grants);
        assert_eq!(rule_of(&other), RuleId::EgressDefaultDeny);
        let review = rules(Activity::Review, Profile::Standard, None);
        assert_eq!(
            rule_of(&decide(&review, "example.org", &grants)),
            RuleId::EgressDefaultDeny
        );
    }

    #[test]
    fn apply_the_profile_to_registry_docs_and_web() {
        let none = GrantHosts(Vec::new());
        let strict_registry = decide(
            &rules(Activity::Implement, Profile::Strict, None),
            "crates.io",
            &none,
        );
        assert!(
            matches!(
                &strict_registry.verdict,
                Verdict::Deny(refusal)
                    if refusal.rule_id == RuleId::EgressReviewDomain && refusal.tier == Tier::Reviewer
            ),
            "{strict_registry:?}"
        );
        let strict = rules(Activity::Research, Profile::Strict, None);
        for raw in ["docs.rs", "example.org"] {
            assert_eq!(
                rule_of(&decide(&strict, raw, &none)),
                RuleId::EgressDefaultDeny
            );
        }
        let standard = rules(Activity::Research, Profile::Standard, None);
        assert_eq!(
            decide(&standard, "example.org", &none).verdict,
            Verdict::Allow(RuleId::EgressResearchQuota)
        );
        let trusting = rules(Activity::Research, Profile::Trusting, None);
        assert_eq!(
            decide(&trusting, "example.org", &none).verdict,
            Verdict::Allow(RuleId::EgressAllowList)
        );
        let trusting_implement = rules(Activity::Implement, Profile::Trusting, None);
        assert_eq!(
            rule_of(&decide(&trusting_implement, "example.org", &none)),
            RuleId::EgressDefaultDeny
        );
    }
}

mod proxy_research_quota {
    use super::{
        Activity, EgressClass, EgressDecision, EgressRules, GrantHosts, Grants, HostClass, Profile,
        ResearchQuota, RuleId, Tier, Verdict, host, rule_of, rules,
    };
    use crate::proxy::rules::RESEARCH_QUOTA;

    fn connect(
        rules: &EgressRules,
        raw: &str,
        grants: &dyn Grants,
        quota: &ResearchQuota,
    ) -> EgressDecision {
        rules.decide(&host(raw), 443, grants, quota).unwrap()
    }

    fn reviewed(decision: &EgressDecision) -> bool {
        matches!(
            &decision.verdict,
            Verdict::Deny(refusal)
                if refusal.rule_id == RuleId::EgressReviewDomain && refusal.tier == Tier::Reviewer
        )
    }

    #[test]
    fn counts_the_registrable_domain_not_the_host() {
        assert_eq!(
            host("docs.example.co.uk").registrable_domain(),
            "example.co.uk"
        );
        assert_eq!(host("a.b.example.com").registrable_domain(), "example.com");
        assert_eq!(host("example.com").registrable_domain(), "example.com");
        assert_eq!(host("co.uk").registrable_domain(), "co.uk");
        assert_eq!(host("[2001:db8::1]").registrable_domain(), "[2001:db8::1]");
    }

    #[test]
    fn opens_the_first_twenty_new_domains_then_sends_each_to_review() {
        let research = rules(Activity::Research, Profile::Standard, None);
        let none = GrantHosts(Vec::new());
        let quota = ResearchQuota::default();
        for index in 0..RESEARCH_QUOTA {
            for prefix in ["www", "api"] {
                let decision = connect(
                    &research,
                    &format!("{prefix}.site{index}.org"),
                    &none,
                    &quota,
                );
                assert_eq!(
                    decision.verdict,
                    Verdict::Allow(RuleId::EgressResearchQuota),
                    "{index}"
                );
                assert_eq!(
                    decision.target_class,
                    Some(HostClass::Open(EgressClass::Web))
                );
            }
        }
        let past = connect(&research, "site20.org", &none, &quota);
        assert!(reviewed(&past), "{past:?}");
        assert_eq!(past.target_class, Some(HostClass::Open(EgressClass::Web)));
        assert!(reviewed(&connect(
            &research,
            "docs.site21.co.uk",
            &none,
            &quota
        )));
        assert_eq!(
            connect(&research, "blog.site0.org", &none, &quota).verdict,
            Verdict::Allow(RuleId::EgressResearchQuota)
        );
    }

    #[test]
    fn leaves_docs_and_granted_hosts_out_of_the_count() {
        let research = rules(Activity::Research, Profile::Standard, None);
        let grants = GrantHosts(vec![host("granted.example.net")]);
        let quota = ResearchQuota::default();
        for raw in ["docs.rs", "developer.mozilla.org", "granted.example.net"] {
            assert_eq!(
                rule_of(&connect(&research, raw, &grants, &quota)),
                RuleId::EgressAllowList,
                "{raw}"
            );
        }
        for index in 0..RESEARCH_QUOTA {
            let raw = format!("site{index}.org");
            assert_eq!(
                rule_of(&connect(&research, &raw, &grants, &quota)),
                RuleId::EgressResearchQuota,
                "{raw}"
            );
        }
        assert!(reviewed(&connect(
            &research,
            "one-more.org",
            &grants,
            &quota
        )));
        assert_eq!(
            rule_of(&connect(&research, "docs.rs", &grants, &quota)),
            RuleId::EgressAllowList
        );
    }

    #[test]
    fn shares_one_count_between_the_runs_of_a_job() {
        let first = rules(Activity::Research, Profile::Standard, None);
        let second = rules(Activity::Research, Profile::Standard, None);
        let none = GrantHosts(Vec::new());
        let job = ResearchQuota::default();
        for index in 0..RESEARCH_QUOTA {
            let run = if index % 2 == 0 { &first } else { &second };
            let raw = format!("site{index}.org");
            assert_eq!(
                rule_of(&connect(run, &raw, &none, &job)),
                RuleId::EgressResearchQuota
            );
        }
        assert!(reviewed(&connect(&first, "new.org", &none, &job)));
        assert!(reviewed(&connect(&second, "new.org", &none, &job)));
        let other_job = ResearchQuota::default();
        assert_eq!(
            rule_of(&connect(&first, "new.org", &none, &other_job)),
            RuleId::EgressResearchQuota
        );
    }

    #[test]
    fn applies_only_to_research_under_the_standard_profile() {
        let none = GrantHosts(Vec::new());
        let quota = ResearchQuota::default();
        let trusting = rules(Activity::Research, Profile::Trusting, None);
        let strict = rules(Activity::Research, Profile::Strict, None);
        let implement = rules(Activity::Implement, Profile::Standard, None);
        for index in 0..=RESEARCH_QUOTA {
            let raw = format!("site{index}.org");
            assert_eq!(
                rule_of(&connect(&trusting, &raw, &none, &quota)),
                RuleId::EgressAllowList
            );
            assert_eq!(
                rule_of(&connect(&strict, &raw, &none, &quota)),
                RuleId::EgressDefaultDeny
            );
            assert_eq!(
                rule_of(&connect(&implement, &raw, &none, &quota)),
                RuleId::EgressDefaultDeny
            );
        }
        let research = rules(Activity::Research, Profile::Standard, None);
        assert_eq!(
            rule_of(&connect(&research, "site0.org", &none, &quota)),
            RuleId::EgressResearchQuota
        );
    }
}

mod proxy_resolved_local {
    use std::io;
    use std::net::{Ipv4Addr, SocketAddr};
    use std::sync::Arc;
    use std::time::Duration;

    use super::{
        Activity, Dial, EgressDecision, GrantHosts, HostClass, Profile, RuleId, TestResult,
        Verdict, connect, read_reply, rules, serve, untouched_upstream,
    };

    /// Answers every name with loopback on the requested port, where the
    /// test's upstream listens, so a missing guard would tunnel to it.
    fn to_loopback(_name: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
        Ok(vec![SocketAddr::from((Ipv4Addr::LOCALHOST, port))])
    }

    /// Answers every name with the cloud metadata address.
    fn to_metadata(_name: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
        Ok(vec![SocketAddr::from((
            Ipv4Addr::new(169, 254, 169, 254),
            port,
        ))])
    }

    fn refused_as_local(resolve: super::super::server::Resolve) -> TestResult {
        let (upstream, address) = untouched_upstream()?;
        let (handle, recorder, _dir) = serve(
            rules(Activity::Research, Profile::Trusting, None),
            Arc::new(GrantHosts(Vec::new())),
            Dial::System(resolve),
        )?;
        let port = address.port();
        let mut client = connect(
            handle.endpoint(),
            &format!("CONNECT public.example.org:{port} HTTP/1.1\r\n\r\n"),
        )?;
        client.set_read_timeout(Some(Duration::from_secs(5)))?;
        let reply = read_reply(&mut client)?;
        assert!(reply.starts_with("HTTP/1.1 403 "), "{reply}");
        let header = format!(
            "\r\nX-Eawf-Denial: {} host=public.example.org\r\n",
            RuleId::EgressLocal.row().id
        );
        assert!(reply.contains(&header), "{reply}");
        assert!(
            upstream
                .accept()
                .is_err_and(|error| error.kind() == io::ErrorKind::WouldBlock)
        );
        handle.stop();
        let decisions = recorder.0.lock().map_err(|error| error.to_string())?;
        let [decision]: &[EgressDecision] = &decisions[..] else {
            return Err(format!("{decisions:?}").into());
        };
        assert_eq!(decision.target_class, Some(HostClass::Local));
        assert!(
            matches!(&decision.verdict, Verdict::Deny(refusal) if refusal.rule_id == RuleId::EgressLocal),
            "{decision:?}"
        );
        Ok(())
    }

    #[test]
    fn refuses_a_public_name_that_resolves_to_loopback() -> TestResult {
        refused_as_local(to_loopback)
    }

    #[test]
    fn refuses_a_public_name_that_resolves_to_the_metadata_address() -> TestResult {
        refused_as_local(to_metadata)
    }
}

mod proxy_denial_header {
    use std::io::ErrorKind;
    use std::sync::Arc;

    use super::{
        Activity, Dial, EgressClass, GrantHosts, HostClass, Profile, RuleId, TestResult, Verdict,
        connect, read_reply, rules, serve, untouched_upstream,
    };

    #[test]
    fn refuses_a_host_in_no_open_class_with_403_and_records_the_refusal() -> TestResult {
        let (upstream, address) = untouched_upstream()?;
        let (handle, recorder, _dir) = serve(
            rules(Activity::Implement, Profile::Standard, None),
            Arc::new(GrantHosts(Vec::new())),
            Dial::Fixed(address),
        )?;
        let mut client = connect(
            handle.endpoint(),
            "CONNECT example.org:443 HTTP/1.1\r\nHost: example.org:443\r\n\r\n",
        )?;
        let reply = read_reply(&mut client)?;
        let mut lines = reply.split("\r\n");
        assert_eq!(lines.next(), Some("HTTP/1.1 403 Forbidden"), "{reply}");
        let denials: Vec<&str> = reply
            .split("\r\n")
            .filter(|line| line.starts_with("X-Eawf-Denial:"))
            .collect();
        assert_eq!(
            denials,
            ["X-Eawf-Denial: egress.default_deny host=example.org"]
        );
        assert!(
            upstream
                .accept()
                .is_err_and(|error| error.kind() == ErrorKind::WouldBlock)
        );
        handle.stop();
        let decisions = recorder.0.lock().map_err(|error| error.to_string())?;
        assert_eq!(decisions.len(), 1);
        let decision = &decisions[0];
        assert_eq!(decision.host, "example.org");
        assert_eq!(decision.port, Some(443));
        assert_eq!(
            decision.target_class,
            Some(HostClass::Open(EgressClass::Web))
        );
        let Verdict::Deny(refusal) = &decision.verdict else {
            return Err(format!("{decision:?}").into());
        };
        assert_eq!(refusal.rule_id, RuleId::EgressDefaultDeny);
        assert_eq!(
            refusal.remedy,
            RuleId::EgressDefaultDeny.row().remedy.unwrap_or_default()
        );
        Ok(())
    }

    #[test]
    fn names_git_remote_for_the_host_of_origin() -> TestResult {
        let (_upstream, address) = untouched_upstream()?;
        let (handle, recorder, _dir) = serve(
            rules(Activity::Research, Profile::Standard, Some("github.com")),
            Arc::new(GrantHosts(Vec::new())),
            Dial::Fixed(address),
        )?;
        let mut client = connect(handle.endpoint(), "CONNECT github.com:443 HTTP/1.1\r\n\r\n")?;
        let reply = read_reply(&mut client)?;
        assert!(reply.starts_with("HTTP/1.1 403 "), "{reply}");
        assert!(
            reply.contains("\r\nX-Eawf-Denial: egress.git_remote host=github.com\r\n"),
            "{reply}"
        );
        handle.stop();
        assert_eq!(
            recorder.0.lock().map_err(|error| error.to_string())?.len(),
            1
        );
        Ok(())
    }

    #[test]
    fn refuses_a_request_that_is_not_a_connect_as_malformed() -> TestResult {
        let (_upstream, address) = untouched_upstream()?;
        let (handle, recorder, _dir) = serve(
            rules(Activity::Research, Profile::Trusting, None),
            Arc::new(GrantHosts(Vec::new())),
            Dial::Fixed(address),
        )?;
        let requests = [
            "GET http://example.org/ HTTP/1.1\r\nHost: example.org\r\n\r\n",
            "CONNECT example.org HTTP/1.1\r\n\r\n",
            "CONNECT example.org:0 HTTP/1.1\r\n\r\n",
            "CONNECT example.org:65536 HTTP/1.1\r\n\r\n",
            "CONNECT a\0b.example.org:443 HTTP/1.1\r\n\r\n",
            "CONNECT 127.1:443 HTTP/1.1\r\n\r\n",
        ];
        for request in requests {
            let mut client = connect(handle.endpoint(), request)?;
            let reply = read_reply(&mut client)?;
            assert!(reply.starts_with("HTTP/1.1 403 "), "{request:?}: {reply}");
            let denials: Vec<&str> = reply
                .split("\r\n")
                .filter(|line| line.starts_with("X-Eawf-Denial:"))
                .collect();
            assert_eq!(denials.len(), 1, "{request:?}: {reply}");
            assert!(
                denials[0].starts_with("X-Eawf-Denial: egress.malformed host="),
                "{request:?}: {reply}"
            );
            assert!(!reply.contains('\0'), "{request:?}");
        }
        handle.stop();
        let decisions = recorder.0.lock().map_err(|error| error.to_string())?;
        assert_eq!(decisions.len(), requests.len());
        assert!(
            decisions
                .iter()
                .all(|decision| decision.target_class.is_none())
        );
        Ok(())
    }
}

mod proxy_never_terminates_tls {
    use std::io::{Read, Write};
    use std::net::{Shutdown, TcpListener};
    use std::sync::Arc;
    use std::thread;

    use super::{
        Activity, Dial, EgressClass, GrantHosts, HostClass, Profile, RuleId, TestResult, Verdict,
        connect, rules, serve,
    };

    /// The start of a TLS 1.3 ClientHello for `api.anthropic.com`: record
    /// header, handshake header, version, random, session id, cipher
    /// suites, compression and the server name extension.
    const CLIENT_HELLO_HEAD: [u8; 60] = [
        0x16, 0x03, 0x01, 0x00, 0xf8, 0x01, 0x00, 0x00, 0xf4, 0x03, 0x03, 0x8a, 0x1f, 0x52, 0x07,
        0xc4, 0x93, 0x5e, 0xd0, 0x2b, 0x61, 0x77, 0x00, 0xfe, 0x13, 0x9c, 0x41, 0x0d, 0x88, 0x2e,
        0xb3, 0x6f, 0x05, 0xda, 0x47, 0x19, 0xe2, 0x70, 0xcc, 0x3a, 0x96, 0x08, 0x5d, 0xf1, 0x24,
        0x00, 0x00, 0x06, 0x13, 0x01, 0x13, 0x02, 0x13, 0x03, 0x01, 0x00, 0x00, 0x00, 0x16, 0x00,
    ];

    fn client_hello() -> Vec<u8> {
        let mut bytes = CLIENT_HELLO_HEAD.to_vec();
        bytes.extend_from_slice(b"\x00\x14\x00\x00\x11api.anthropic.com");
        // Every byte value, CR and LF and NUL among them, so nothing in
        // the tunnel may treat the stream as text.
        bytes.extend((0..=255_u8).cycle().take(1024));
        bytes
    }

    /// A ServerHello record followed by enough opaque bytes to cross
    /// several copy buffers.
    fn server_reply() -> Vec<u8> {
        let mut bytes = vec![
            0x16, 0x03, 0x03, 0x00, 0x7a, 0x02, 0x00, 0x00, 0x76, 0x03, 0x03,
        ];
        let mut state: u32 = 0x9e37_79b9;
        bytes.extend((0..200_000).map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state.to_le_bytes()[0]
        }));
        bytes
    }

    #[test]
    fn passes_a_client_hello_and_the_reply_through_unchanged() -> TestResult {
        let upstream = TcpListener::bind("127.0.0.1:0")?;
        let address = upstream.local_addr()?;
        let hello = client_hello();
        let reply = server_reply();
        let hello_len = hello.len();
        let upstream_reply = reply.clone();
        let upstream_side = thread::spawn(move || -> std::io::Result<Vec<u8>> {
            let (mut stream, _) = upstream.accept()?;
            let mut received = vec![0_u8; hello_len];
            stream.read_exact(&mut received)?;
            stream.write_all(&upstream_reply)?;
            stream.shutdown(Shutdown::Write)?;
            let mut rest = Vec::new();
            stream.read_to_end(&mut rest)?;
            received.extend(rest);
            Ok(received)
        });
        let (handle, recorder, _dir) = serve(
            rules(Activity::Implement, Profile::Standard, None),
            Arc::new(GrantHosts(Vec::new())),
            Dial::Fixed(address),
        )?;
        let mut client = connect(
            handle.endpoint(),
            "CONNECT api.anthropic.com:443 HTTP/1.1\r\nHost: api.anthropic.com:443\r\n\r\n",
        )?;
        let established = b"HTTP/1.1 200 Connection Established\r\n\r\n";
        let mut head = vec![0_u8; established.len()];
        client.read_exact(&mut head)?;
        assert_eq!(head, established);
        client.write_all(&hello)?;
        let mut received = Vec::new();
        client.read_to_end(&mut received)?;
        drop(client);
        let upstream_received = upstream_side.join().map_err(|_| "upstream panicked")??;
        assert_eq!(upstream_received, hello, "client to upstream bytes changed");
        assert_eq!(received.len(), reply.len());
        assert!(received == reply, "upstream to client bytes changed");
        handle.stop();
        let decisions = recorder.0.lock().map_err(|error| error.to_string())?;
        assert_eq!(decisions.len(), 1);
        assert_eq!(
            decisions[0].verdict,
            Verdict::Allow(RuleId::EgressAllowList)
        );
        assert_eq!(
            decisions[0].target_class,
            Some(HostClass::Open(EgressClass::Provider))
        );
        Ok(())
    }

    #[test]
    fn forwards_bytes_the_client_sent_with_its_request_head() -> TestResult {
        let upstream = TcpListener::bind("127.0.0.1:0")?;
        let address = upstream.local_addr()?;
        let upstream_side = thread::spawn(move || -> std::io::Result<Vec<u8>> {
            let (mut stream, _) = upstream.accept()?;
            let mut received = Vec::new();
            stream.read_to_end(&mut received)?;
            Ok(received)
        });
        let (handle, _recorder, _dir) = serve(
            rules(Activity::Implement, Profile::Standard, None),
            Arc::new(GrantHosts(Vec::new())),
            Dial::Fixed(address),
        )?;
        let mut request = b"CONNECT api.anthropic.com:443 HTTP/1.1\r\n\r\n".to_vec();
        request.extend_from_slice(&client_hello());
        let mut client = handle.endpoint().connect()?;
        client.write_all(&request)?;
        let mut head = [0_u8; 39];
        client.read_exact(&mut head)?;
        drop(client);
        let upstream_received = upstream_side.join().map_err(|_| "upstream panicked")??;
        assert_eq!(upstream_received, client_hello());
        handle.stop();
        Ok(())
    }

    #[test]
    fn holds_no_tls_crate_certificate_or_key() {
        let manifest = include_str!("../../Cargo.toml");
        let dependencies = manifest
            .split("[dependencies]")
            .nth(1)
            .and_then(|rest| rest.split("\n[").next())
            .unwrap_or_default();
        let tls_crates = [
            ["rust", "ls"].concat(),
            ["open", "ssl"].concat(),
            ["native", "-tls"].concat(),
            ["bor", "ing"].concat(),
            ["schan", "nel"].concat(),
            ["security", "-framework"].concat(),
            ["webpki", ""].concat(),
        ];
        for name in &tls_crates {
            assert!(!dependencies.contains(name.as_str()), "{name}");
        }
        let sources = [
            include_str!("mod.rs"),
            include_str!("host.rs"),
            include_str!("rules.rs"),
            include_str!("server.rs"),
        ];
        let markers = [
            ["-----BEGIN", " "].concat(),
            ["PRIVATE", " KEY"].concat(),
            ["CERTIFI", "CATE-----"].concat(),
        ];
        for source in sources {
            for marker in markers.iter().chain(&tls_crates) {
                assert!(!source.contains(marker.as_str()), "{marker}");
            }
        }
    }
}

mod proxy_self_test {
    use super::{TestResult, scratch};
    use crate::proxy::server::self_test;

    #[test]
    fn passes_one_allowed_and_one_refused_connect() -> TestResult {
        let dir = scratch()?;
        self_test(&dir)?;
        assert!(!dir.join("proxy-self-test.sock").exists());
        Ok(())
    }
}

mod proxy_endpoint {
    use std::sync::Arc;

    use super::{
        Activity, Dial, GrantHosts, Profile, TestResult, rules, serve, untouched_upstream,
    };
    use crate::proxy::server::Endpoint;

    #[test]
    fn binds_the_platform_endpoint_and_releases_it_on_stop() -> TestResult {
        let (_upstream, address) = untouched_upstream()?;
        let (handle, _recorder, dir) = serve(
            rules(Activity::None, Profile::Standard, None),
            Arc::new(GrantHosts(Vec::new())),
            Dial::Fixed(address),
        )?;
        let endpoint = handle.endpoint().clone();
        match &endpoint {
            #[cfg(target_os = "linux")]
            Endpoint::Socket(path) => assert_eq!(path, &dir.join("proxy.sock")),
            #[cfg(not(target_os = "linux"))]
            Endpoint::Loopback(address) => {
                assert!(!dir.join("proxy.sock").exists());
                assert!(address.ip().is_loopback());
                assert_ne!(address.port(), 0);
            }
        }
        handle.stop();
        assert!(endpoint.connect().is_err());
        Ok(())
    }
}

mod connect_limit {
    use std::io::{self, ErrorKind, Read, Write};
    use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use super::super::connect::Connector;
    use super::{
        Activity, Dial, GrantAll, Profile, Proxy, ProxyHandle, Recorder, RunEgress, Stream,
        TestResult, connect, read_reply, rules, scratch,
    };

    /// Longer than any step takes, unless a limit does not hold.
    const PATIENCE: Duration = Duration::from_secs(10);

    const SHORT: Duration = Duration::from_millis(200);

    const ESTABLISHED: &str = "HTTP/1.1 200 Connection Established\r\n\r\n";

    /// Returns a public address, the last group of which is `last`: 1 is one
    /// that answers.
    fn address(last: u16) -> SocketAddr {
        SocketAddr::from(([0x2001, 0xdb8, 0, 0, 0, 0, 0, last], 443))
    }

    /// Reaches an upstream that echoes at `address(1)`, and gets no answer
    /// from any other address.
    fn open(to: &SocketAddr, limit: Duration) -> io::Result<TcpStream> {
        if *to != address(1) {
            std::thread::sleep(limit);
            return Err(ErrorKind::TimedOut.into());
        }
        let upstream = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let stream = TcpStream::connect_timeout(&upstream.local_addr()?, limit)?;
        std::thread::spawn(move || {
            let (far, _) = upstream.accept()?;
            io::copy(&mut &far, &mut &far)
        });
        Ok(stream)
    }

    /// Asks a proxy with the limits `each` and `total` for a host with the
    /// addresses `dial` resolves to.
    fn ask(
        dial: Dial,
        each: Duration,
        total: Duration,
    ) -> Result<(ProxyHandle, Stream, PathBuf), Box<dyn std::error::Error>> {
        let dir = scratch()?;
        let proxy = Proxy::bind(&dir.join("proxy.sock"))?.serve_with(
            RunEgress {
                rules: rules(Activity::Implement, Profile::Standard, None),
                grants: Arc::new(GrantAll),
                quota: Arc::default(),
                sink: Arc::new(Recorder::default()),
                review: None,
                dial,
            },
            Connector { open, each, total },
        )?;
        let client = connect(
            proxy.endpoint(),
            "CONNECT api.anthropic.com:443 HTTP/1.1\r\n\r\n",
        )?;
        client.set_read_timeout(Some(PATIENCE))?;
        Ok((proxy, client, dir))
    }

    /// Stops `proxy` and removes its folder.
    fn end(proxy: ProxyHandle, dir: &Path) -> TestResult {
        proxy.stop();
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    /// Reads as much as `expected` is long, and finds it there.
    fn expect(client: &mut Stream, expected: &str) -> TestResult {
        let mut got = vec![0_u8; expected.len()];
        client.read_exact(&mut got)?;
        assert_eq!(String::from_utf8_lossy(&got), expected);
        Ok(())
    }

    #[test]
    fn of_a_silent_first_address_leads_to_the_second() -> TestResult {
        let dial = Dial::System(|_, _| Ok(vec![address(2), address(1)]));
        let asked = Instant::now();
        let (proxy, mut client, dir) = ask(dial, SHORT, PATIENCE)?;
        expect(&mut client, ESTABLISHED)?;
        assert!(asked.elapsed() >= SHORT, "the first address had its time");
        client.write_all(b"ping")?;
        expect(&mut client, "ping")?;
        end(proxy, &dir)
    }

    /// Without the total, the many addresses would take 20 seconds and the
    /// single one 10.
    #[test]
    fn of_all_addresses_together_ends_in_a_502() -> TestResult {
        let many = Dial::System(|_, _| Ok((2..102).map(address).collect()));
        let one = Dial::System(|_, _| Ok(vec![address(2)]));
        for (dial, each) in [(many, SHORT), (one, PATIENCE)] {
            let total = SHORT * 3 / 2;
            let asked = Instant::now();
            let (proxy, mut client, dir) = ask(dial, each, total)?;
            let reply = read_reply(&mut client)?;
            let took = asked.elapsed();
            assert!(reply.starts_with("HTTP/1.1 502 "), "{reply}");
            assert!((total..PATIENCE / 2).contains(&took), "{took:?}");
            end(proxy, &dir)?;
        }
        Ok(())
    }

    #[test]
    fn does_not_end_a_silent_tunnel() -> TestResult {
        let dial = Dial::System(|_, _| Ok(vec![address(1)]));
        let (proxy, mut client, dir) = ask(dial, SHORT, SHORT)?;
        expect(&mut client, ESTABLISHED)?;
        std::thread::sleep(SHORT * 3);
        client.write_all(b"ping")?;
        expect(&mut client, "ping")?;
        end(proxy, &dir)
    }

    #[test]
    fn of_a_run_is_10_seconds_an_address_and_30_together() {
        assert_eq!(Connector::SYSTEM.each, Duration::from_secs(10));
        assert_eq!(Connector::SYSTEM.total, Duration::from_secs(30));
    }
}
