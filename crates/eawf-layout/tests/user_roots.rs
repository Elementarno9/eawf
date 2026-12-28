//! The per-instance user roots on Linux, macOS and Windows, checked on every
//! host through the pure resolver, and the instance name grammar.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use eawf_layout::{Endpoint, Env, Instance, InstanceError, System, User, UserRoots};

const LINUX_HOME: &str = "/h/ada";
const MACOS_HOME: &str = "/h/ada";
const WINDOWS_HOME: &str = r"D:\profiles\ada";
const APPDATA: &str = r"D:\profiles\ada\AppData\Roaming";
const LOCALAPPDATA: &str = r"D:\profiles\ada\AppData\Local";
const SID: &str = "S-1-5-21-1004336348-1177238915-682003330-1001";

/// The instances spec 12's check names, plus the longest and a hyphenated
/// name for the checks that hold for every instance.
const INSTANCES: [&str; 2] = ["default", "dev"];
const EVERY_INSTANCE: [&str; 4] = ["default", "dev", "test-0a1b2c3d", "abcdefghijklmnop"];

fn user(system: System, home: &str, vars: &[(&str, &str)]) -> User {
    User {
        system,
        env: vars.iter().copied().collect(),
        home: PathBuf::from(home),
    }
}

fn socket(roots: &UserRoots) -> Option<&Path> {
    match &roots.endpoint {
        Endpoint::Socket(path) => Some(path),
        Endpoint::Pipe(_) => None,
    }
}

/// Whether `path` is `base` or lies under it, for paths built with `sep`.
fn at_or_under(path: &Path, base: &str, sep: char) -> bool {
    let path = path.to_string_lossy();
    path == base || path.starts_with(&format!("{base}{sep}"))
}

fn every_path(roots: &UserRoots) -> Vec<&Path> {
    let mut paths = vec![
        roots.config.as_path(),
        roots.hub_home.as_path(),
        roots.cache.as_path(),
        roots.claude_token.as_path(),
        roots.hub_json.as_path(),
    ];
    paths.extend(socket(roots));
    paths
}

#[test]
fn user_roots_table_linux_without_xdg_uses_the_home_dot_folders() {
    for name in INSTANCES {
        let roots = user(System::Linux, LINUX_HOME, &[]).roots(&Instance::parse(name).unwrap());
        assert_eq!(
            roots.config,
            PathBuf::from(format!("/h/ada/.config/eawf/{name}"))
        );
        assert_eq!(
            roots.hub_home,
            PathBuf::from(format!("/h/ada/.local/state/eawf/{name}"))
        );
        assert_eq!(
            roots.cache,
            PathBuf::from(format!("/h/ada/.cache/eawf/{name}"))
        );
    }
}

#[test]
fn user_roots_table_linux_with_xdg_uses_each_base_directory() {
    let vars = [
        ("XDG_CONFIG_HOME", "/x/conf"),
        ("XDG_STATE_HOME", "/x/state"),
        ("XDG_CACHE_HOME", "/x/cache"),
    ];
    for name in INSTANCES {
        let roots = user(System::Linux, LINUX_HOME, &vars).roots(&Instance::parse(name).unwrap());
        assert_eq!(roots.config, PathBuf::from(format!("/x/conf/eawf/{name}")));
        assert_eq!(
            roots.hub_home,
            PathBuf::from(format!("/x/state/eawf/{name}"))
        );
        assert_eq!(roots.cache, PathBuf::from(format!("/x/cache/eawf/{name}")));
    }
}

#[test]
fn user_roots_table_linux_treats_empty_and_relative_xdg_as_unset() {
    let vars = [
        ("XDG_CONFIG_HOME", ""),
        ("XDG_STATE_HOME", "relative/state"),
        ("XDG_CACHE_HOME", ""),
    ];
    let roots = user(System::Linux, LINUX_HOME, &vars).roots(&Instance::parse("dev").unwrap());
    assert_eq!(roots.config, PathBuf::from("/h/ada/.config/eawf/dev"));
    assert_eq!(
        roots.hub_home,
        PathBuf::from("/h/ada/.local/state/eawf/dev")
    );
    assert_eq!(roots.cache, PathBuf::from("/h/ada/.cache/eawf/dev"));
}

#[test]
fn user_roots_table_macos_uses_library_and_ignores_xdg() {
    let vars = [
        ("XDG_CONFIG_HOME", "/x/conf"),
        ("XDG_STATE_HOME", "/x/state"),
        ("XDG_CACHE_HOME", "/x/cache"),
    ];
    for name in INSTANCES {
        for vars in [&vars[..], &[]] {
            let roots =
                user(System::MacOs, MACOS_HOME, vars).roots(&Instance::parse(name).unwrap());
            assert_eq!(
                roots.config,
                PathBuf::from(format!("/h/ada/.config/eawf/{name}"))
            );
            assert_eq!(
                roots.hub_home,
                PathBuf::from(format!("/h/ada/Library/Application Support/eawf/{name}"))
            );
            assert_eq!(
                roots.cache,
                PathBuf::from(format!("/h/ada/Library/Caches/eawf/{name}"))
            );
        }
    }
}

#[test]
fn user_roots_table_windows_uses_appdata_and_localappdata() {
    let vars = [("APPDATA", APPDATA), ("LOCALAPPDATA", LOCALAPPDATA)];
    for name in INSTANCES {
        let roots =
            user(System::Windows, WINDOWS_HOME, &vars).roots(&Instance::parse(name).unwrap());
        assert_eq!(
            roots.config,
            PathBuf::from(format!(r"{APPDATA}\eawf\{name}"))
        );
        assert_eq!(
            roots.hub_home,
            PathBuf::from(format!(r"{LOCALAPPDATA}\eawf\{name}"))
        );
        assert_eq!(
            roots.cache,
            PathBuf::from(format!(r"{LOCALAPPDATA}\eawf\{name}\cache"))
        );
    }
}

#[test]
fn user_roots_table_windows_without_appdata_uses_the_known_folder_defaults() {
    let roots = user(System::Windows, WINDOWS_HOME, &[("APPDATA", "")])
        .roots(&Instance::parse("dev").unwrap());
    assert_eq!(
        roots.config,
        PathBuf::from(r"D:\profiles\ada\AppData\Roaming\eawf\dev")
    );
    assert_eq!(
        roots.hub_home,
        PathBuf::from(r"D:\profiles\ada\AppData\Local\eawf\dev")
    );
    assert_eq!(
        roots.cache,
        PathBuf::from(r"D:\profiles\ada\AppData\Local\eawf\dev\cache")
    );
}

#[test]
fn user_roots_table_host_resolves_the_compiled_system() {
    let host = User::host().unwrap();
    let expected = if cfg!(target_os = "macos") {
        System::MacOs
    } else if cfg!(windows) {
        System::Windows
    } else {
        System::Linux
    };
    assert_eq!(host.system, expected);
    assert_eq!(System::host(), expected);
    let roots = host.roots(&Instance::parse("dev").unwrap());
    assert!(!roots.config.as_os_str().is_empty());
}

#[test]
fn user_roots_socket_linux_lies_under_xdg_runtime_dir() {
    for name in INSTANCES {
        let roots = user(
            System::Linux,
            LINUX_HOME,
            &[("XDG_RUNTIME_DIR", "/run/user/1000")],
        )
        .roots(&Instance::parse(name).unwrap());
        let run = format!("/run/user/1000/eawf/{name}");
        assert_eq!(socket(&roots), Some(Path::new(&format!("{run}/hub.sock"))));
        assert_eq!(roots.hub_json, PathBuf::from(format!("{run}/hub.json")));
    }
}

#[test]
fn user_roots_socket_linux_without_runtime_dir_lies_in_the_hub_home() {
    for vars in [
        &[][..],
        &[("XDG_RUNTIME_DIR", "")],
        &[("XDG_RUNTIME_DIR", "run/1000")],
    ] {
        let roots = user(System::Linux, LINUX_HOME, vars).roots(&Instance::parse("dev").unwrap());
        assert_eq!(
            socket(&roots),
            Some(Path::new("/h/ada/.local/state/eawf/dev/run/hub.sock"))
        );
        assert_eq!(
            roots.hub_json,
            PathBuf::from("/h/ada/.local/state/eawf/dev/run/hub.json")
        );
    }
}

#[test]
fn user_roots_socket_macos_lies_under_eawf_run() {
    for name in INSTANCES {
        let roots = user(System::MacOs, MACOS_HOME, &[]).roots(&Instance::parse(name).unwrap());
        let run = format!("/h/ada/.eawf-run/{name}");
        assert_eq!(socket(&roots), Some(Path::new(&format!("{run}/hub.sock"))));
        assert_eq!(roots.hub_json, PathBuf::from(format!("{run}/hub.json")));
    }
}

#[test]
fn user_roots_socket_macos_keeps_a_103_byte_path_under_the_home() {
    // 76 bytes of home plus "/.eawf-run/default/hub.sock" is 103 bytes.
    let home = format!("/h/{}", "a".repeat(73));
    let roots = user(System::MacOs, &home, &[]).roots(&Instance::parse("default").unwrap());
    let path = socket(&roots).unwrap();
    assert_eq!(
        path,
        Path::new(&format!("{home}/.eawf-run/default/hub.sock"))
    );
    assert_eq!(path.as_os_str().len(), 103);
}

#[test]
fn user_roots_socket_macos_falls_back_to_the_short_root_at_104_bytes() {
    let home = format!("/h/{}", "a".repeat(74));
    let roots = user(System::MacOs, &home, &[]).roots(&Instance::parse("default").unwrap());
    let path = socket(&roots).unwrap();
    assert!(
        path.starts_with("/tmp"),
        "{path:?} is not under the short root"
    );
    assert!(path.as_os_str().len() < 104);
}

#[test]
fn user_roots_socket_macos_short_root_differs_per_instance_and_is_stable() {
    let home = format!("/h/{}", "a".repeat(120));
    let keys = [
        ("default", "748381e948105573"),
        ("dev", "4dacaf128cd82455"),
        ("test-0a1b2c3d", "dc1764b5f4db2e75"),
        ("abcdefghijklmnop", "f928080ec3017cde"),
    ];
    for (name, key) in keys {
        let roots = user(System::MacOs, &home, &[]).roots(&Instance::parse(name).unwrap());
        let run = format!("/tmp/eawf-{key}");
        let path = socket(&roots).unwrap();
        assert_eq!(path, Path::new(&format!("{run}/hub.sock")));
        assert!(path.as_os_str().len() < 104);
        assert_eq!(roots.hub_json, PathBuf::from(format!("{run}/hub.json")));
    }
}

#[test]
fn user_roots_socket_linux_keeps_a_103_byte_path_in_the_hub_home() {
    // 68 bytes of home plus "/.local/state/eawf/dev/run/hub.sock" is 103.
    let home = format!("/h/{}", "a".repeat(65));
    let roots = user(System::Linux, &home, &[]).roots(&Instance::parse("dev").unwrap());
    let path = socket(&roots).unwrap();
    assert_eq!(
        path,
        Path::new(&format!("{home}/.local/state/eawf/dev/run/hub.sock"))
    );
    assert_eq!(path.as_os_str().len(), 103);
}

#[test]
fn user_roots_socket_linux_falls_back_to_the_short_root_at_104_bytes() {
    let long_home = format!("/h/{}", "a".repeat(66));
    let long_runtime = format!("/r/{}", "a".repeat(90));
    let cases = [
        user(System::Linux, &long_home, &[]),
        user(
            System::Linux,
            LINUX_HOME,
            &[("XDG_RUNTIME_DIR", long_runtime.as_str())],
        ),
    ];
    for case in cases {
        let roots = case.roots(&Instance::parse("dev").unwrap());
        let path = socket(&roots).unwrap();
        assert!(
            path.starts_with("/tmp"),
            "{path:?} is not under the short root"
        );
        assert!(path.as_os_str().len() < 104);
        assert_eq!(roots.hub_json, path.with_file_name("hub.json"));
    }
}

#[test]
fn user_roots_socket_eawf_home_keeps_a_103_byte_path_under_it() {
    // 90 bytes of home plus "/run/hub.sock" is 103 bytes.
    let eawf_home = format!("/t/{}", "e".repeat(87));
    for system in [System::Linux, System::MacOs] {
        let roots = user(system, LINUX_HOME, &[("EAWF_HOME", eawf_home.as_str())])
            .roots(&Instance::parse("dev").unwrap());
        let path = socket(&roots).unwrap();
        assert_eq!(path, Path::new(&format!("{eawf_home}/run/hub.sock")));
        assert_eq!(path.as_os_str().len(), 103);
    }
}

#[test]
fn user_roots_socket_eawf_home_falls_back_to_a_short_root_keyed_by_the_home() {
    let eawf_home = format!("/t/{}", "e".repeat(120));
    for system in [System::Linux, System::MacOs] {
        for name in EVERY_INSTANCE {
            let roots = user(system, LINUX_HOME, &[("EAWF_HOME", eawf_home.as_str())])
                .roots(&Instance::parse(name).unwrap());
            assert_eq!(
                socket(&roots),
                Some(Path::new("/tmp/eawf-c0d4aa8c39c7c539/hub.sock"))
            );
            assert_eq!(
                roots.hub_json,
                PathBuf::from("/tmp/eawf-c0d4aa8c39c7c539/hub.json")
            );
            assert_eq!(roots.hub_home, PathBuf::from(&eawf_home));
        }
    }
}

#[test]
fn user_roots_socket_eawf_home_on_windows_stays_under_a_long_home() {
    let eawf_home = format!(r"D:\t\{}", "e".repeat(120));
    let roots = user(
        System::Windows,
        WINDOWS_HOME,
        &[("EAWF_HOME", eawf_home.as_str())],
    )
    .roots(&Instance::parse("dev").unwrap());
    assert_eq!(
        socket(&roots),
        Some(Path::new(&format!(r"{eawf_home}\run\hub.sock")))
    );
}

#[test]
fn user_roots_socket_macos_short_root_differs_per_home() {
    let instance = Instance::parse("dev").unwrap();
    let first = user(System::MacOs, &format!("/h/{}", "a".repeat(120)), &[]).roots(&instance);
    let second = user(System::MacOs, &format!("/h/{}", "b".repeat(120)), &[]).roots(&instance);
    assert_ne!(socket(&first), socket(&second));
}

#[test]
fn user_roots_socket_eawf_home_short_root_differs_per_home() {
    let instance = Instance::parse("dev").unwrap();
    let [first, second] = ["e", "f"].map(|letter| {
        let eawf_home = format!("/t/{}", letter.repeat(120));
        user(
            System::Linux,
            LINUX_HOME,
            &[("EAWF_HOME", eawf_home.as_str())],
        )
        .roots(&instance)
    });
    assert_ne!(socket(&first), socket(&second));
}

#[test]
fn user_roots_socket_windows_is_a_pipe_named_by_instance_and_sid() {
    let vars = [("LOCALAPPDATA", LOCALAPPDATA)];
    let expected = [
        ("default", format!(r"\\.\pipe\eawf-hub-{SID}")),
        ("dev", format!(r"\\.\pipe\eawf-hub-dev-{SID}")),
    ];
    for (name, pipe) in expected {
        let roots =
            user(System::Windows, WINDOWS_HOME, &vars).roots(&Instance::parse(name).unwrap());
        let Endpoint::Pipe(endpoint) = &roots.endpoint else {
            unreachable!(
                "the Windows endpoint of {name} is not a pipe: {:?}",
                roots.endpoint
            );
        };
        assert_eq!(endpoint.name(SID), pipe);
        assert_eq!(
            roots.hub_json,
            PathBuf::from(format!(r"{LOCALAPPDATA}\eawf\{name}\hub.json"))
        );
    }
}

#[test]
fn user_roots_eawf_home_moves_every_root_under_it_on_every_system() {
    let cases = [
        (System::Linux, LINUX_HOME, "/t/home", '/'),
        (System::MacOs, MACOS_HOME, "/t/home", '/'),
        (System::Windows, WINDOWS_HOME, r"D:\t\home", '\\'),
    ];
    for (system, home, eawf_home, sep) in cases {
        let vars = [
            ("EAWF_HOME", eawf_home),
            ("XDG_CONFIG_HOME", "/x/conf"),
            ("XDG_STATE_HOME", "/x/state"),
            ("XDG_CACHE_HOME", "/x/cache"),
            ("XDG_RUNTIME_DIR", "/run/user/1000"),
            ("APPDATA", APPDATA),
            ("LOCALAPPDATA", LOCALAPPDATA),
        ];
        for name in EVERY_INSTANCE {
            let roots = user(system, home, &vars).roots(&Instance::parse(name).unwrap());
            assert_eq!(roots.hub_home, PathBuf::from(eawf_home));
            assert_eq!(
                roots.config,
                PathBuf::from(format!("{eawf_home}{sep}config"))
            );
            assert_eq!(roots.cache, PathBuf::from(format!("{eawf_home}{sep}cache")));
            assert_eq!(
                roots.endpoint,
                Endpoint::Socket(PathBuf::from(format!("{eawf_home}{sep}run{sep}hub.sock")))
            );
            assert_eq!(
                roots.hub_json,
                PathBuf::from(format!("{eawf_home}{sep}run{sep}hub.json"))
            );
            for path in every_path(&roots) {
                assert!(
                    at_or_under(path, eawf_home, sep),
                    "{path:?} lies outside {eawf_home}"
                );
            }
        }
    }
}

#[test]
fn user_roots_eawf_home_empty_applies_the_system_table() {
    let roots = user(System::Linux, LINUX_HOME, &[("EAWF_HOME", "")])
        .roots(&Instance::parse("dev").unwrap());
    assert_eq!(
        roots,
        user(System::Linux, LINUX_HOME, &[]).roots(&Instance::parse("dev").unwrap())
    );
    assert_eq!(
        roots.hub_home,
        PathBuf::from("/h/ada/.local/state/eawf/dev")
    );
}

#[test]
fn instance_name_grammar_accepts_lowercase_names_up_to_16_characters() {
    for name in [
        "default",
        "dev",
        "test-0a1b2c3d",
        "a",
        "a-",
        "z9",
        "abcdefghijklmnop",
    ] {
        assert_eq!(
            Instance::parse(name).map(|instance| instance.as_str().to_owned()),
            Ok(name.to_owned())
        );
    }
}

#[test]
fn instance_name_grammar_refuses_other_names_with_a_typed_error() {
    let refused = [
        ("", InstanceError::Empty),
        ("Dev", InstanceError::BadStart { found: 'D' }),
        ("1dev", InstanceError::BadStart { found: '1' }),
        ("-dev", InstanceError::BadStart { found: '-' }),
        ("abcdefghijklmnopq", InstanceError::TooLong { len: 17 }),
        (
            "a/b",
            InstanceError::BadChar {
                found: '/',
                index: 1,
            },
        ),
        (
            r"a\b",
            InstanceError::BadChar {
                found: '\\',
                index: 1,
            },
        ),
        (
            "dev ",
            InstanceError::BadChar {
                found: ' ',
                index: 3,
            },
        ),
        (
            "devA",
            InstanceError::BadChar {
                found: 'A',
                index: 3,
            },
        ),
        (
            "d\u{e9}v",
            InstanceError::BadChar {
                found: '\u{e9}',
                index: 1,
            },
        ),
    ];
    for (name, error) in refused {
        assert_eq!(Instance::parse(name), Err(error), "{name:?}");
    }
}

#[test]
fn instance_name_grammar_keeps_every_root_out_of_the_0_7_folders() {
    let long_home = format!("/h/{}", "a".repeat(120));
    let windows_vars = [("APPDATA", APPDATA), ("LOCALAPPDATA", LOCALAPPDATA)];
    let cases = [
        (user(System::Linux, LINUX_HOME, &[]), LINUX_HOME, '/'),
        (
            user(
                System::Linux,
                LINUX_HOME,
                &[("XDG_RUNTIME_DIR", "/run/user/1000")],
            ),
            LINUX_HOME,
            '/',
        ),
        (user(System::MacOs, MACOS_HOME, &[]), MACOS_HOME, '/'),
        (user(System::MacOs, &long_home, &[]), &long_home, '/'),
        (user(System::Windows, WINDOWS_HOME, &[]), WINDOWS_HOME, '\\'),
        (
            user(System::Windows, WINDOWS_HOME, &windows_vars),
            WINDOWS_HOME,
            '\\',
        ),
    ];
    for (user, home, sep) in cases {
        for name in EVERY_INSTANCE {
            let roots = user.roots(&Instance::parse(name).unwrap());
            for path in every_path(&roots) {
                for owned in [".eawf", ".eawfd"] {
                    let owned = format!("{home}{sep}{owned}");
                    assert!(!at_or_under(path, &owned, sep), "{path:?} reaches {owned}");
                }
            }
        }
    }
}

#[test]
fn user_roots_eawf_home_set_twice_takes_the_last_value() {
    let env: Env = [("EAWF_HOME", "/first"), ("EAWF_HOME", "/second")]
        .into_iter()
        .collect();
    let roots = User {
        system: System::Linux,
        env,
        home: PathBuf::from(LINUX_HOME),
    }
    .roots(&Instance::parse("dev").unwrap());
    assert_eq!(roots.hub_home, PathBuf::from("/second"));
}

#[test]
fn user_roots_socket_short_root_is_one_folder_for_every_spelling_of_the_home() {
    let long = "e".repeat(120);
    let spellings = [
        format!("/t/{long}"),
        format!("/t/{long}/"),
        format!("//t//{long}//"),
        format!("/t/./{long}/."),
    ];
    for system in [System::Linux, System::MacOs] {
        for eawf_home in &spellings {
            let roots = user(system, LINUX_HOME, &[("EAWF_HOME", eawf_home.as_str())])
                .roots(&Instance::parse("dev").unwrap());
            assert_eq!(
                socket(&roots),
                Some(Path::new("/tmp/eawf-c0d4aa8c39c7c539/hub.sock")),
                "{eawf_home}"
            );
        }
    }
}

#[test]
fn user_roots_socket_under_a_short_home_drops_redundant_separators() {
    for eawf_home in ["/t/home/", "//t/./home"] {
        let roots = user(System::Linux, LINUX_HOME, &[("EAWF_HOME", eawf_home)])
            .roots(&Instance::parse("dev").unwrap());
        // `Path` equality ignores repeated separators; the bytes do not.
        let path = socket(&roots).map(Path::as_os_str);
        assert_eq!(path, Some(OsStr::new("/t/home/run/hub.sock")));
        assert_eq!(roots.hub_json.as_os_str(), "/t/home/run/hub.json");
    }
}

#[test]
fn user_roots_socket_keeps_parent_segments_it_cannot_resolve() {
    let roots = user(System::Linux, LINUX_HOME, &[("EAWF_HOME", "/t/a/../home")])
        .roots(&Instance::parse("dev").unwrap());
    let path = socket(&roots).map(Path::as_os_str);
    assert_eq!(path, Some(OsStr::new("/t/a/../home/run/hub.sock")));
}

#[test]
fn user_roots_claude_sdk_root_linux_uses_xdg_data_home_or_local_share() {
    assert_eq!(
        user(System::Linux, LINUX_HOME, &[]).claude_sdk_root(),
        PathBuf::from("/h/ada/.local/share/eawf/sdk/claude")
    );
    assert_eq!(
        user(System::Linux, LINUX_HOME, &[("XDG_DATA_HOME", "/x/data")]).claude_sdk_root(),
        PathBuf::from("/x/data/eawf/sdk/claude")
    );
    for unset in ["", "relative/data"] {
        assert_eq!(
            user(System::Linux, LINUX_HOME, &[("XDG_DATA_HOME", unset)]).claude_sdk_root(),
            PathBuf::from("/h/ada/.local/share/eawf/sdk/claude"),
            "{unset:?}"
        );
    }
}

#[test]
fn user_roots_claude_sdk_root_macos_and_windows_use_their_data_folders() {
    assert_eq!(
        user(System::MacOs, MACOS_HOME, &[("XDG_DATA_HOME", "/x/data")]).claude_sdk_root(),
        PathBuf::from("/h/ada/Library/Application Support/eawf/sdk/claude")
    );
    assert_eq!(
        user(
            System::Windows,
            WINDOWS_HOME,
            &[("LOCALAPPDATA", LOCALAPPDATA)]
        )
        .claude_sdk_root(),
        PathBuf::from(format!(r"{LOCALAPPDATA}\eawf\sdk\claude"))
    );
    assert_eq!(
        user(System::Windows, WINDOWS_HOME, &[("LOCALAPPDATA", "")]).claude_sdk_root(),
        PathBuf::from(r"D:\profiles\ada\AppData\Local\eawf\sdk\claude")
    );
}

#[test]
fn user_roots_claude_sdk_root_lies_outside_every_instance_root() {
    for (system, home, sep) in [
        (System::Linux, LINUX_HOME, '/'),
        (System::MacOs, MACOS_HOME, '/'),
        (System::Windows, WINDOWS_HOME, '\\'),
    ] {
        let user = user(system, home, &[]);
        let sdk = user.claude_sdk_root();
        for name in EVERY_INSTANCE {
            let roots = user.roots(&Instance::parse(name).unwrap());
            for root in every_path(&roots) {
                assert!(
                    !at_or_under(&sdk, &root.to_string_lossy(), sep),
                    "{system:?} {name}: {} under {}",
                    sdk.display(),
                    root.display()
                );
            }
        }
    }
}

#[test]
fn user_roots_claude_sdk_root_lies_in_the_test_home_on_every_system() {
    for (system, home, sep) in [
        (System::Linux, LINUX_HOME, '/'),
        (System::MacOs, MACOS_HOME, '/'),
        (System::Windows, WINDOWS_HOME, '\\'),
    ] {
        let sdk = user(system, home, &[("EAWF_HOME", "/t/home")]).claude_sdk_root();
        assert_eq!(
            sdk,
            PathBuf::from(format!("/t/home{sep}sdk{sep}claude")),
            "{system:?}"
        );
    }
}

#[test]
fn the_claude_token_lies_in_the_hub_home_of_every_system() {
    let test_home = [("EAWF_HOME", "/tmp/home")];
    for (system, home, vars, sep) in [
        (System::Linux, LINUX_HOME, &[][..], '/'),
        (System::Linux, LINUX_HOME, &test_home[..], '/'),
        (System::MacOs, MACOS_HOME, &[][..], '/'),
        (System::Windows, WINDOWS_HOME, &[][..], '\\'),
    ] {
        let roots = user(system, home, vars).roots(&Instance::parse("dev").unwrap());
        let expected = format!("{}{sep}claude-token", roots.hub_home.display());
        assert_eq!(roots.claude_token, PathBuf::from(expected));
    }
}
