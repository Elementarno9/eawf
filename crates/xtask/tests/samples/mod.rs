//! The leak and secret samples of the scan tests, joined at test runtime.
//!
//! Every value is invented. Each sample is joined from fragments, so no
//! tracked line holds an address, machine path, private host or token as
//! one literal: the push scanner of the development box, which also
//! decodes base64, the leak scan of `cargo xtask scan` and detect-secrets
//! read this source and stay quiet, while the joined values make them
//! fire.

#![allow(
    dead_code,
    reason = "each test binary including this module uses only part of it"
)]

/// The stand-in machine name; the leak scan reports it bare only through
/// its deny list.
pub const MACHINE: &str = "quillon-box";

/// The stand-in user name of every sample path.
const USER: &str = "rowan";

/// Each pattern detector of detect-secrets, and `IPPublicDetector`, with
/// the fragments of its sample line.
const TOKENS: [(&str, &[&str]); 25] = [
    (
        "ArtifactoryDetector",
        &["artifactory: ", "AK", "C3FbfxoxDuB9", "IB7wct7M6qdtz"],
    ),
    ("AWSKeyDetector", &["aws: ", "AK", "IAJM7MQGO", "OAP91UEXH"]),
    (
        "AzureStorageKeyDetector",
        &[
            "Account",
            "Key=",
            "31Sb5sxqkMPEPYc8ThzT0PHptexiO4xMtg0FYiXVTxS2",
            "Pk678yBVsdCXvoS5nzUczSbcw4LgoVfyGrRzbF9FH640",
        ],
    ),
    (
        "BasicAuthDetector",
        &["https://fixture:", "BCdgR8Rw", "XOACEA0f", "@example.com/"],
    ),
    (
        "CloudantDetector",
        &[
            "https://acct:",
            "d55dfe2e18d9424ed831c66e70fbf458",
            "0dd468c320438a0c80b7bbb0756884b5",
            "@acct.",
            "cloudant.com",
        ],
    ),
    (
        "DiscordBotTokenDetector",
        &[
            "discord: ",
            "MsbkMR1ugke2",
            "0TLYBQxF7971",
            ".",
            "cVf",
            "Itd",
            ".",
            "pAgv6cbcXtUil",
            "pUtKI4gCAqn8rT",
        ],
    ),
    (
        "GitHubTokenDetector",
        &[
            "github: ",
            "gh",
            "p_",
            "7VI4UKPRJz8xd0AbwP",
            "Gsb8VglwTYUDrmeI5X",
        ],
    ),
    (
        "GitLabTokenDetector",
        &["gitlab: ", "gl", "pat-", "FsPovFt4Xu", "ddyGeEn1Ir"],
    ),
    (
        "IbmCloudIamDetector",
        &[
            "ibm_cloud_iam_api_key",
            " = \"",
            "5bxITgZKn9bxZj81Arq8TN",
            "3q0cZs2IyIbLlhb5RtNgYR",
            "\"",
        ],
    ),
    (
        "IbmCosHmacDetector",
        &[
            "ibm_cos_hmac_secret_access_key",
            " = \"",
            "b52350bcf5c3e1e41f48f198",
            "7305b5254c3b55463e3fcd70",
            "\"",
        ],
    ),
    ("IPPublicDetector", &["host: ", "203.0", ".113.47"]),
    (
        "JwtTokenDetector",
        &[
            "jwt: ",
            "eyJhbGciOiAiSFMyNTYi",
            "LCAidHlwIjogIkpXVCJ9",
            ".",
            "eyJzdWIiOiAiZml4dHVyZSIsI",
            "CJpYXQiOiAxNzAwMDAwMDAwfQ",
            ".",
            "9QTa4eLyxMWaHSDOHCeTN",
            "4LvWKwyYh5kMVHodoCq4Zk",
        ],
    ),
    (
        "KeywordDetector",
        &["password", " = \"", "KAH3CiWagH", "1fARBZebXv", "\""],
    ),
    (
        "MailchimpDetector",
        &[
            "mailchimp: ",
            "di8mhzkmxxdgvs01",
            "3qgnpf84vszovqw2",
            "-us12",
        ],
    ),
    (
        "NpmDetector",
        &[
            "//registry.npmjs.org/:_auth",
            "Token=",
            "np",
            "m_",
            "YFPZuMcCsgCW22941n",
            "aAuF5qjhVF5cOvVdpF",
        ],
    ),
    (
        "OpenAIDetector",
        &[
            "openai: ",
            "sk",
            "-",
            "nRNjlu0ukT",
            "a2PpDFrSoq",
            "T3Blbk",
            "FJbmxSp4DxB",
            "euceiudt0Cg",
        ],
    ),
    (
        "PrivateKeyDetector",
        &["-----BEGIN", " RSA PRIVATE", " KEY-----"],
    ),
    (
        "PypiTokenDetector",
        &[
            "pypi: ",
            "pypi-",
            "AgEIcHlwaS5vcmc",
            "o5z7rr5oHb8pazX8urkCeqChIfsmJIoYdXx6",
            "G0pXNFuyu5esYOtqM6rrBtVuOOphcIiVOFjS",
        ],
    ),
    (
        "SendGridDetector",
        &[
            "sendgrid: ",
            "SG",
            ".",
            "b5MsGheKsyx",
            "BresDZbd5D2",
            ".",
            "OQc4qRuBHzT8lpjRVu3RW",
            "QfdsY8uqEG2uvx4VjFm8jk",
        ],
    ),
    (
        "SlackDetector",
        &[
            "slack: ",
            "xo",
            "xb-",
            "1234567890",
            "-",
            "a71wevx69rmb",
            "ft3493sryt6o",
        ],
    ),
    (
        "SoftlayerDetector",
        &[
            "softlayer_api_key",
            " = \"",
            "0w97a25p6nr8k7ummw9pvf3wn232y59u",
            "gz2bjlr43lfyrvz3pkki8azae4uexo4d",
            "\"",
        ],
    ),
    (
        "SquareOAuthDetector",
        &[
            "square: ",
            "sq0",
            "csp-",
            "4vVagKbzR3ejOYAdshZKp",
            "akPs8cre1YXLbkiycmwUhY",
        ],
    ),
    (
        "StripeDetector",
        &["stripe: ", "sk_", "live_", "Bq8w4lJFH0NN", "XNg4kk3Deuxi"],
    ),
    (
        "TelegramBotTokenDetector",
        &[
            "telegram: ",
            "583920174",
            ":",
            "7iz1EQ0oWc3avuVnK",
            "8Vgb65DVGHX5a7ozrL",
        ],
    ),
    (
        "TwilioKeyDetector",
        &["twilio: ", "AC", "34dvl6z7uw2l5yke", "kpbaf6sw0r8jrpcb"],
    ),
];

/// The stand-in personal address.
fn address() -> String {
    ["rowan.vale", "quillmail.co"].join("@")
}

/// `MACHINE` under the local suffix.
fn local_host() -> String {
    [MACHINE, "local"].join(".")
}

/// The macOS home source folder of `USER`.
fn mac_src() -> String {
    ["", "Users", USER, "src"].join("/")
}

/// The JSON fields of a row holding a personal address, an absolute path
/// and a private hostname at once.
fn every_kind() -> String {
    let (address, mac_src, local_host) = (address(), mac_src(), local_host());
    format!(r#""by":"{address}","cwd":"{mac_src}","host":"{local_host}""#)
}

/// The text of `allowed.txt`: near-misses the leak scan passes, and the
/// row of every kind behind the `eawf: allow-leak` marker on its last line.
pub fn allowed() -> String {
    let outside = ["172.32", "0.1"].join(".");
    let past_shared = ["100.128", "0.1"].join(".");
    let every_kind = every_kind();
    format!(
        "Reviewed-by: reviewer@example.com
Built by ci@build.example and checked by qa@box.test
Co-authored-by: Claude <noreply@anthropic.com>
Signed-off-by: fixture <12345+fixture@users.noreply.github.com>
Pinned eawf@0.1.0 and @scope/package@1.2.3
    @pytest.fixture
Paths /usr/srv/data, host/srv/data and ./home/rowan stay relative
Public 8.8.8.8, outside {outside} and {past_shared}, version 1.2.3.4.5
dev.localhost and state.internal() are no hostnames
{{{every_kind}}} eawf: allow-leak
"
    )
}

/// The text of `ledger.jsonl`, one leak per row: the address, the macOS,
/// work-folder, home, WSL and Windows paths, the local and tailnet names,
/// a private and a shared address, the bare machine name, and the row of
/// every kind.
pub fn ledger() -> String {
    let address = address();
    let mac_src = mac_src();
    let work = ["", "srv", "work", USER, "eawf"].join("/");
    let home = ["", "home", USER, ".cache/eawf/run.log"].join("/");
    let wsl = ["", "mnt", "c", "Users", USER, "eawf"].join("/");
    let windows = ["C:", "Users", USER, "eawf"].join(r"\\");
    let local_host = local_host();
    let tailnet = [MACHINE, "tail1a2b3c", "ts", "net"].join(".");
    let private = ["192.168", "40.12"].join(".");
    let shared = ["100.101", "102.103"].join(".");
    let every_kind = every_kind();
    format!(
        r#"{{"kind":"artifact","record_key":"art-0001","payload":{{"author":"{address}","text":"review notes"}}}}
{{"kind":"state","path":"{mac_src}/eawf/.ea/state.json"}}
{{"kind":"artifact","cwd":"{work}"}}
{{"kind":"task","log":"{home}"}}
{{"kind":"artifact","cwd":"{wsl}"}}
{{"kind":"artifact","cwd":"{windows}"}}
{{"kind":"decision","host":"{local_host}"}}
{{"kind":"task","host":"{tailnet}"}}
{{"kind":"task","addr":"{private}"}}
{{"kind":"task","addr":"{shared}"}}
{{"kind":"state","hostname":"{MACHINE}"}}
{{"kind":"artifact",{every_kind}}}
"#
    )
}

/// The text of `pyproject.toml`, with the address on its author line.
pub fn pyproject() -> String {
    let address = address();
    format!(
        r#"[project]
name = "fixture"
dynamic = ["version"]
description = "Stand-in of the old package metadata"
readme = "README.md"
requires-python = ">=3.14"
license = {{ text = "MIT" }}
authors = [
    {{ name = "fixture-handle", email = "{address}" }},
]
"#
    )
}

/// Each detector of `TOKENS` with its joined sample line.
pub fn tokens() -> Vec<(&'static str, String)> {
    TOKENS
        .iter()
        .map(|(detector, parts)| (*detector, parts.concat()))
        .collect()
}
