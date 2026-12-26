//! Repository identity: the main checkout found from any tree of a
//! repository, the managed test on its `.ea/`, and the identity refusals.
//! Every fixture tree is built in a temporary folder at test time.

use std::error::Error;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use eawf_layout::{Class, DiscoverError, Env, Repo};

/// A test that stops at the first fixture step that fails.
type TestResult = Result<(), Box<dyn Error>>;

/// A temporary folder removed when the test ends, whatever its outcome.
struct Scratch(PathBuf);

impl Scratch {
    /// Creates an empty folder unique to this test process and `name`; the
    /// path is canonical and plain so git takes it and it compares equal to
    /// the paths git prints.
    fn new(name: &str) -> io::Result<Self> {
        let dir =
            std::env::temp_dir().join(format!("eawf-layout-repo-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir)?;
        Ok(Self(Repo::without_verbatim_prefix(fs::canonicalize(&dir)?)))
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.0.join(rel)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Runs git in `dir` with the user's global and system config ignored, so
/// a configured hooks path or default branch cannot change the fixture.
fn git(dir: &Path, args: &[&str]) -> io::Result<()> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "user.name=eawf test",
            "-c",
            "user.email=test@example.invalid",
        ])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", dir.join("no-global-config"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()?;
    if output.status.success() {
        return Ok(());
    }
    Err(io::Error::other(format!(
        "git {args:?} in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&output.stderr)
    )))
}

/// Makes a repository with one empty commit at `dir`.
fn repo_with_commit(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    git(dir, &["init", "--quiet"])?;
    git(dir, &["commit", "--quiet", "--allow-empty", "-m", "init"])
}

fn mkdir(path: &Path) -> io::Result<()> {
    fs::create_dir_all(path)
}

/// Writes an empty file at `path`, creating its parent folders.
fn touch(path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, "")
}

fn no_env() -> Env {
    Env::default()
}

fn root_env(root: impl Into<std::ffi::OsString>) -> Env {
    [("EAWF_ROOT", root.into())].into_iter().collect()
}

/// The variable that marks a run of this test binary whose `PATH` names
/// only an empty folder, where every git spawn of a discovery fails.
const NO_GIT_RUN: &str = "EAWF_LAYOUT_TEST_NO_GIT";

/// Runs `check` where no git can be started: in a child of this test
/// binary that runs only `test`, with `PATH` naming an empty folder, the
/// git variables discovery reads unset and then `vars` set. A discovery that spawns git
/// there returns [`DiscoverError::Git`], so the outcome shows whether git
/// was asked.
fn without_git(
    test: &str,
    vars: &[(&str, &str)],
    check: impl FnOnce() -> TestResult,
) -> TestResult {
    if std::env::var_os(NO_GIT_RUN).is_some() {
        return check();
    }
    let scratch = Scratch::new(&format!("{test}-path"))?;
    let output = Command::new(std::env::current_exe()?)
        .args([test, "--exact", "--nocapture"])
        .env("PATH", &scratch.0)
        .env(NO_GIT_RUN, "1")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .envs(vars.iter().copied())
        .output()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    // A filter that matches no test also exits 0.
    if output.status.success() && stdout.contains("1 passed") {
        return Ok(());
    }
    Err(format!(
        "{test} without git: {}\n{stdout}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    )
    .into())
}

#[test]
fn repo_discover_outside_git_resolves_without_running_git() -> TestResult {
    without_git(
        "repo_discover_outside_git_resolves_without_running_git",
        &[],
        || {
            let scratch = Scratch::new("outside-no-git")?;
            let cwd = scratch.path("a/b");
            mkdir(&cwd)?;

            assert_eq!(
                Repo::discover(&cwd, &no_env()),
                Err(DiscoverError::NotManaged { main_root: cwd })
            );
            Ok(())
        },
    )
}

#[test]
fn repo_discover_outside_git_with_a_git_variable_still_asks_git() -> TestResult {
    // Git reads these from the process, so they are set there, not in
    // the Env discovery takes.
    for name in ["GIT_DIR", "GIT_WORK_TREE"] {
        without_git(
            "repo_discover_outside_git_with_a_git_variable_still_asks_git",
            &[(name, "elsewhere")],
            || {
                let scratch = Scratch::new("outside-git-var")?;
                let cwd = scratch.path("cwd");
                mkdir(&cwd)?;
                let found = Repo::discover(&cwd, &no_env());
                assert!(matches!(found, Err(DiscoverError::Git { .. })), "{found:?}");
                Ok(())
            },
        )?;
    }
    Ok(())
}

/// Builds by hand, as git is not runnable where it is called, the three
/// entries that make `dir` a git directory to git: `HEAD`, `objects/` and
/// `refs/`; `objects` is left out when `objects` is false.
fn git_directory(dir: &Path, objects: bool) -> io::Result<()> {
    mkdir(&dir.join("refs/heads"))?;
    if objects {
        mkdir(&dir.join("objects"))?;
    }
    fs::write(dir.join("HEAD"), "ref: refs/heads/main\n")
}

#[test]
fn repo_discover_outside_git_inside_a_bare_repository_still_asks_git() -> TestResult {
    without_git(
        "repo_discover_outside_git_inside_a_bare_repository_still_asks_git",
        &[],
        || {
            let scratch = Scratch::new("outside-bare")?;
            let bare = scratch.path("bare.git");
            git_directory(&bare, true)?;
            fs::write(bare.join("config"), "[core]\n\tbare = true\n")?;
            for cwd in [bare.clone(), bare.join("refs/heads")] {
                let found = Repo::discover(&cwd, &no_env());
                assert!(
                    matches!(found, Err(DiscoverError::Git { .. })),
                    "{}: {found:?}",
                    cwd.display()
                );
            }
            Ok(())
        },
    )
}

#[test]
fn repo_discover_outside_git_inside_a_separate_git_dir_still_asks_git() -> TestResult {
    without_git(
        "repo_discover_outside_git_inside_a_separate_git_dir_still_asks_git",
        &[],
        || {
            let scratch = Scratch::new("outside-separate")?;
            let gitdir = scratch.path("modules/tree");
            git_directory(&gitdir, true)?;
            fs::write(gitdir.join("config"), "[core]\n\tworktree = ../../tree\n")?;
            let found = Repo::discover(&gitdir.join("objects"), &no_env());
            assert!(matches!(found, Err(DiscoverError::Git { .. })), "{found:?}");
            Ok(())
        },
    )
}

#[test]
fn repo_discover_outside_git_inside_a_git_directory_with_commondir_still_asks_git() -> TestResult {
    without_git(
        "repo_discover_outside_git_inside_a_git_directory_with_commondir_still_asks_git",
        &[],
        || {
            let scratch = Scratch::new("outside-commondir")?;
            // A linked worktree's own git directory: `HEAD` and `commondir`,
            // with no `refs/` or `objects/` of its own.
            let admin = scratch.path("common/worktrees/tree");
            mkdir(&admin)?;
            fs::write(admin.join("HEAD"), "ref: refs/heads/main\n")?;
            fs::write(admin.join("commondir"), "../..\n")?;
            let found = Repo::discover(&admin, &no_env());
            assert!(matches!(found, Err(DiscoverError::Git { .. })), "{found:?}");
            // `HEAD` alone makes no git directory.
            fs::remove_file(admin.join("commondir"))?;
            assert_eq!(
                Repo::discover(&admin, &no_env()),
                Err(DiscoverError::NotManaged { main_root: admin })
            );
            Ok(())
        },
    )
}

/// Makes `link` a directory junction to `target`. `mklink /J` needs no
/// privilege, unlike a symbolic link; `cmd` is named by `ComSpec`, as the
/// `PATH` of a run without git names no folder of programs.
#[cfg(windows)]
fn junction(link: &Path, target: &Path) -> io::Result<()> {
    let cmd = std::env::var_os("ComSpec").ok_or_else(|| io::Error::other("ComSpec is not set"))?;
    let output = Command::new(cmd)
        .args(["/C", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .output()?;
    if output.status.success() {
        return Ok(());
    }
    Err(io::Error::other(format!(
        "mklink /J {}: {}",
        link.display(),
        String::from_utf8_lossy(&output.stderr)
    )))
}

#[cfg(windows)]
#[test]
fn repo_discover_outside_git_a_junction_in_a_checkout_to_outside_reads_as_outside() -> TestResult {
    without_git(
        "repo_discover_outside_git_a_junction_in_a_checkout_to_outside_reads_as_outside",
        &[],
        || {
            let scratch = Scratch::new("outside-junction")?;
            let main = scratch.path("main");
            mkdir(&main.join(".git"))?;
            let sub = main.join("sub");
            mkdir(&sub)?;
            let target = scratch.path("outside").join("target");
            mkdir(&target)?;
            let link = main.join("link");
            junction(&link, &target)?;
            // The junction's own ancestors hold `.git`; those of the folder
            // it names do not, and only the named folder counts.
            assert_eq!(
                Repo::discover(&link, &no_env()),
                Err(DiscoverError::NotManaged { main_root: link })
            );
            let found = Repo::discover(&sub, &no_env());
            assert!(matches!(found, Err(DiscoverError::Git { .. })), "{found:?}");
            Ok(())
        },
    )
}

#[test]
fn repo_discover_outside_git_a_folder_without_objects_is_a_git_directory_only_by_variable()
-> TestResult {
    let test =
        "repo_discover_outside_git_a_folder_without_objects_is_a_git_directory_only_by_variable";
    // Git takes GIT_OBJECT_DIRECTORY in place of the folder's `objects/`;
    // each child sees one of the two environments.
    for vars in [&[][..], &[("GIT_OBJECT_DIRECTORY", "elsewhere")][..]] {
        without_git(test, vars, || {
            let scratch = Scratch::new("outside-no-objects")?;
            let dir = scratch.path("half");
            git_directory(&dir, false)?;
            let found = Repo::discover(&dir, &no_env());
            if std::env::var_os("GIT_OBJECT_DIRECTORY").is_some() {
                assert!(matches!(found, Err(DiscoverError::Git { .. })), "{found:?}");
            } else {
                assert_eq!(found, Err(DiscoverError::NotManaged { main_root: dir }));
            }
            Ok(())
        })?;
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn repo_discover_outside_git_a_symlinked_or_unresolvable_cwd_still_asks_git() -> TestResult {
    without_git(
        "repo_discover_outside_git_a_symlinked_or_unresolvable_cwd_still_asks_git",
        &[],
        || {
            let scratch = Scratch::new("outside-symlink")?;
            let deep = scratch.path("main/src/deep");
            mkdir(&deep)?;
            mkdir(&scratch.path("main/.git"))?;
            let link = scratch.path("link");
            std::os::unix::fs::symlink(&deep, &link)?;
            // The link's own ancestors hold no `.git`; the folder it names
            // does, and git walks from there.
            for cwd in [link, scratch.path("missing")] {
                let found = Repo::discover(&cwd, &no_env());
                assert!(
                    matches!(found, Err(DiscoverError::Git { .. })),
                    "{}: {found:?}",
                    cwd.display()
                );
            }
            Ok(())
        },
    )
}

#[test]
fn repo_discover_outside_git_under_a_git_or_ea_holder_still_asks_git() -> TestResult {
    without_git(
        "repo_discover_outside_git_under_a_git_or_ea_holder_still_asks_git",
        &[],
        || {
            let scratch = Scratch::new("outside-holder")?;
            touch(&scratch.path("git-file/.git"))?;
            mkdir(&scratch.path("git-folder/.git"))?;
            mkdir(&scratch.path("ea-folder/.ea"))?;
            for holder in ["git-file", "git-folder", "ea-folder"] {
                let cwd = scratch.path(holder).join("sub");
                mkdir(&cwd)?;
                let found = Repo::discover(&cwd, &no_env());
                assert!(
                    matches!(found, Err(DiscoverError::Git { .. })),
                    "{holder}: {found:?}"
                );
            }
            Ok(())
        },
    )
}

#[test]
fn repo_discover_classes_four_trees_give_the_four_classes() -> TestResult {
    let scratch = Scratch::new("classes")?;
    let managed = scratch.path("managed");
    let legacy07 = scratch.path("legacy07");
    let legacy06 = scratch.path("legacy06");
    let bare_tree = scratch.path("none");
    for dir in [&managed, &legacy07, &legacy06, &bare_tree] {
        mkdir(dir)?;
        git(dir, &["init", "--quiet"])?;
    }
    mkdir(&managed.join(".ea/state"))?;
    mkdir(&legacy07.join(".ea/generations"))?;
    touch(&legacy06.join(".ea/state.json"))?;

    for (dir, class) in [
        (&managed, Class::Managed),
        (&legacy07, Class::Legacy07),
        (&legacy06, Class::Legacy06),
    ] {
        assert_eq!(
            Repo::discover(dir, &no_env()),
            Ok(Repo {
                main_root: dir.clone(),
                class
            })
        );
    }
    assert_eq!(
        Repo::discover(&bare_tree, &no_env()),
        Err(DiscoverError::NotManaged {
            main_root: bare_tree.clone()
        })
    );
    Ok(())
}

/// A fixture tree: its name, the folders and the files it holds, and the
/// class the managed test gives it (`None` for not managed).
type Tree = (
    &'static str,
    &'static [&'static str],
    &'static [&'static str],
    Option<Class>,
);

#[test]
fn repo_discover_classes_boundary_trees_follow_the_managed_test() -> TestResult {
    let scratch = Scratch::new("class-bounds")?;
    let cases: [Tree; 5] = [
        // An import in progress holds both trees and is still a 0.7 tree.
        (
            "importing",
            &[".ea/state", ".ea/generations"],
            &[],
            Some(Class::Legacy07),
        ),
        (
            "both",
            &[".ea/state"],
            &[".ea/state.json"],
            Some(Class::Managed),
        ),
        ("gen-file", &[], &[".ea/generations"], Some(Class::Legacy07)),
        ("state-file", &[], &[".ea/state"], None),
        ("empty-ea", &[".ea"], &[], None),
    ];
    for (name, dirs, files, class) in cases {
        let root = scratch.path(name);
        mkdir(&root)?;
        git(&root, &["init", "--quiet"])?;
        for rel in dirs {
            mkdir(&root.join(rel))?;
        }
        for rel in files {
            touch(&root.join(rel))?;
        }
        let found = Repo::discover(&root, &no_env());
        match class {
            Some(class) => assert_eq!(
                found,
                Ok(Repo {
                    main_root: root,
                    class
                }),
                "{name}"
            ),
            None => assert_eq!(
                found,
                Err(DiscoverError::NotManaged { main_root: root }),
                "{name}"
            ),
        }
    }
    Ok(())
}

#[test]
fn repo_discover_classes_from_a_subfolder_finds_the_checkout_root() -> TestResult {
    let scratch = Scratch::new("subfolder")?;
    let main = scratch.path("main");
    mkdir(&main.join(".ea/state"))?;
    git(&main, &["init", "--quiet"])?;
    let deep = main.join("src/deep");
    mkdir(&deep)?;

    let found = Repo::discover(&deep, &no_env()).unwrap();

    assert_eq!(found.main_root, main);
    assert_eq!(found.class, Class::Managed);
    Ok(())
}

#[test]
fn repo_discover_linked_worktree_and_main_checkout_share_one_main_root() -> TestResult {
    let scratch = Scratch::new("linked")?;
    let main = scratch.path("main");
    repo_with_commit(&main)?;
    mkdir(&main.join(".ea/state"))?;
    let inside = main.join(".ea/worktrees/task");
    let outside = scratch.path("outside");
    git(
        &main,
        &[
            "worktree",
            "add",
            "--quiet",
            "--detach",
            inside.to_str().unwrap(),
        ],
    )?;
    git(
        &main,
        &[
            "worktree",
            "add",
            "--quiet",
            "--detach",
            outside.to_str().unwrap(),
        ],
    )?;
    // Each linked tree holds an .ea of its own that would classify
    // differently if it were used.
    mkdir(&inside.join(".ea/generations"))?;
    touch(&outside.join(".ea/state.json"))?;

    let expected = Ok(Repo {
        main_root: main.clone(),
        class: Class::Managed,
    });
    assert_eq!(Repo::discover(&main, &no_env()), expected);
    assert_eq!(Repo::discover(&inside, &no_env()), expected);
    assert_eq!(Repo::discover(&outside, &no_env()), expected);
    assert_eq!(Repo::discover(&outside.join(".ea"), &no_env()), expected);
    Ok(())
}

#[test]
fn repo_discover_linked_worktree_own_ea_never_stands_in_for_the_main_checkout() -> TestResult {
    let scratch = Scratch::new("linked-own-ea")?;
    let main = scratch.path("main");
    repo_with_commit(&main)?;
    let tree = scratch.path("tree");
    git(
        &main,
        &[
            "worktree",
            "add",
            "--quiet",
            "--detach",
            tree.to_str().unwrap(),
        ],
    )?;
    mkdir(&tree.join(".ea/state"))?;

    assert_eq!(
        Repo::discover(&tree, &no_env()),
        Err(DiscoverError::NotManaged { main_root: main })
    );
    Ok(())
}

#[test]
fn repo_discover_refusals_eawf_root_naming_a_linked_worktree() -> TestResult {
    let scratch = Scratch::new("refuse-linked")?;
    let main = scratch.path("main");
    repo_with_commit(&main)?;
    mkdir(&main.join(".ea/state"))?;
    let tree = scratch.path("tree");
    git(
        &main,
        &[
            "worktree",
            "add",
            "--quiet",
            "--detach",
            tree.to_str().unwrap(),
        ],
    )?;
    mkdir(&tree.join(".ea/state"))?;

    let err = Repo::discover(&main, &root_env(&tree)).unwrap_err();

    assert_eq!(err, DiscoverError::LinkedWorktree { dir: tree.clone() });
    assert_eq!(
        err.to_string(),
        format!(
            "{} is a linked worktree; its .ea is never used. Unset it or point it at the main checkout",
            tree.display()
        )
    );
    assert_eq!(err.exit(), 1);
    Ok(())
}

#[test]
fn repo_discover_refusals_bare_repository() -> TestResult {
    let scratch = Scratch::new("refuse-bare")?;
    let bare = scratch.path("bare.git");
    mkdir(&bare)?;
    git(&bare, &["init", "--quiet", "--bare"])?;
    mkdir(&bare.join(".ea/state"))?;

    let err = Repo::discover(&bare, &no_env()).unwrap_err();

    assert_eq!(err, DiscoverError::Bare);
    assert_eq!(
        err.to_string(),
        "bare repository: pass -w <checkout> or set EAWF_ROOT"
    );
    assert_eq!(err.exit(), 1);
    Ok(())
}

#[test]
fn repo_discover_refusals_linked_worktree_of_a_bare_repository() -> TestResult {
    let scratch = Scratch::new("refuse-bare-linked")?;
    let source = scratch.path("source");
    repo_with_commit(&source)?;
    let bare = scratch.path("bare.git");
    git(
        &scratch.0,
        &[
            "clone",
            "--quiet",
            "--bare",
            source.to_str().unwrap(),
            bare.to_str().unwrap(),
        ],
    )?;
    let tree = scratch.path("tree");
    git(
        &bare,
        &[
            "worktree",
            "add",
            "--quiet",
            "--detach",
            tree.to_str().unwrap(),
        ],
    )?;
    mkdir(&tree.join(".ea/state"))?;

    assert_eq!(Repo::discover(&tree, &no_env()), Err(DiscoverError::Bare));
    Ok(())
}

#[test]
fn repo_discover_refusals_separate_git_dir_without_core_worktree_is_bare() -> TestResult {
    let scratch = Scratch::new("refuse-separate")?;
    let tree = scratch.path("tree");
    mkdir(&tree)?;
    git(
        &tree,
        &[
            "init",
            "--quiet",
            "--separate-git-dir",
            scratch.path("gitdir").to_str().unwrap(),
        ],
    )?;
    mkdir(&tree.join(".ea/state"))?;

    assert_eq!(Repo::discover(&tree, &no_env()), Err(DiscoverError::Bare));
    Ok(())
}

#[test]
fn repo_discover_refusals_git_repository_without_ea() -> TestResult {
    let scratch = Scratch::new("refuse-unmanaged")?;
    let main = scratch.path("main");
    mkdir(&main)?;
    git(&main, &["init", "--quiet"])?;
    let sub = main.join("sub");
    mkdir(&sub)?;

    let err = Repo::discover(&sub, &no_env()).unwrap_err();

    assert_eq!(
        err,
        DiscoverError::NotManaged {
            main_root: main.clone()
        }
    );
    assert_eq!(
        err.to_string(),
        format!("not an eawf repository: {}", main.display())
    );
    assert_eq!(err.exit(), 1);
    Ok(())
}

#[test]
fn repo_discover_core_worktree_names_the_main_checkout_of_a_separate_git_dir() -> TestResult {
    let scratch = Scratch::new("core-worktree")?;
    let tree = scratch.path("tree");
    let gitdir = scratch.path("modules/tree");
    mkdir(&tree)?;
    mkdir(&scratch.path("modules"))?;
    git(
        &tree,
        &[
            "init",
            "--quiet",
            "--separate-git-dir",
            gitdir.to_str().unwrap(),
        ],
    )?;
    // A submodule records its checkout relative to its git directory.
    git(&tree, &["config", "core.worktree", "../../tree"])?;
    mkdir(&tree.join(".ea/state"))?;

    assert_eq!(
        Repo::discover(&tree, &no_env()),
        Ok(Repo {
            main_root: tree,
            class: Class::Managed
        })
    );
    Ok(())
}

#[test]
fn repo_discover_gitless_walks_up_to_the_nearest_ea() -> TestResult {
    let scratch = Scratch::new("gitless")?;
    let outer = scratch.path("outer");
    touch(&outer.join(".ea/state.json"))?;
    let inner = outer.join("inner");
    mkdir(&inner.join(".ea/state"))?;
    let deep = inner.join("a/b");
    mkdir(&deep)?;

    assert_eq!(
        Repo::discover(&deep, &no_env()),
        Ok(Repo {
            main_root: inner.clone(),
            class: Class::Managed
        })
    );
    assert_eq!(
        Repo::discover(&inner, &no_env()),
        Ok(Repo {
            main_root: inner,
            class: Class::Managed
        })
    );
    assert_eq!(
        Repo::discover(&outer.join("x"), &no_env()),
        Ok(Repo {
            main_root: outer,
            class: Class::Legacy06
        })
    );
    Ok(())
}

#[test]
fn repo_discover_gitless_without_any_ea_is_not_managed_at_the_cwd() -> TestResult {
    let scratch = Scratch::new("gitless-none")?;
    let cwd = scratch.path("a/b");
    mkdir(&cwd)?;

    assert_eq!(
        Repo::discover(&cwd, &no_env()),
        Err(DiscoverError::NotManaged { main_root: cwd })
    );
    Ok(())
}

#[test]
fn repo_discover_gitless_eawf_root_naming_a_main_checkout_wins_over_the_cwd() -> TestResult {
    let scratch = Scratch::new("root-wins")?;
    let named = scratch.path("named");
    repo_with_commit(&named)?;
    mkdir(&named.join(".ea/generations"))?;
    let cwd = scratch.path("cwd");
    mkdir(&cwd)?;
    git(&cwd, &["init", "--quiet"])?;
    mkdir(&cwd.join(".ea/state"))?;

    assert_eq!(
        Repo::discover(&cwd, &root_env(&named)),
        Ok(Repo {
            main_root: named,
            class: Class::Legacy07
        })
    );
    Ok(())
}

#[test]
fn repo_discover_gitless_eawf_root_may_name_a_gitless_or_relative_folder() -> TestResult {
    let scratch = Scratch::new("root-gitless")?;
    let named = scratch.path("named");
    mkdir(&named.join(".ea/state"))?;
    let cwd = scratch.path("cwd");
    touch(&cwd.join(".ea/state.json"))?;
    let expected = Ok(Repo {
        main_root: named,
        class: Class::Managed,
    });

    assert_eq!(
        Repo::discover(&cwd, &root_env(scratch.path("named"))),
        expected
    );
    assert_eq!(Repo::discover(&scratch.0, &root_env("named")), expected);
    Ok(())
}

#[test]
fn repo_discover_gitless_empty_eawf_root_counts_as_unset() -> TestResult {
    let scratch = Scratch::new("root-empty")?;
    let cwd = scratch.path("cwd");
    mkdir(&cwd.join(".ea/state"))?;

    assert_eq!(
        Repo::discover(&cwd, &root_env("")),
        Ok(Repo {
            main_root: cwd,
            class: Class::Managed
        })
    );
    Ok(())
}
