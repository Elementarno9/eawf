//! The one-document rule of `--json` for the failures no code of the
//! closed set names: a `NEEDS_OPERATOR` exit, a hub call that fails
//! without a refusal, and a defect of eawf each print exactly one refusal
//! envelope on stdout whose `message` names the cause, and nothing else.

use std::error::Error;
use std::fs;
use std::path::Path;
use std::process::{Output, Stdio};

use eawf_layout::process::command;
use eawf_model::error::{ExitCode, RefusalEnvelope};
use serde_json::Value;
use tempfile::TempDir;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// Runs `eawf` with `args` in `cwd`, against the fresh hub home `home`,
/// with `extra` set.
fn eawf(cwd: &Path, home: &Path, args: &[&str], extra: &[(&str, &Path)]) -> TestResult<Output> {
    let mut command = command(env!("CARGO_BIN_EXE_eawf"));
    command
        .args(args)
        .current_dir(cwd)
        .env("EAWF_HOME", home)
        .env_remove("EAWF_INSTANCE")
        .env_remove("EAWF_ROOT")
        .stdin(Stdio::null());
    for (name, value) in extra {
        command.env(name, value);
    }
    Ok(command.output()?)
}

/// Returns the one refusal envelope on stdout, after checking that stdout
/// holds exactly one JSON document, that the document is a refusal with
/// `exit`, and that it names its cause by a code or a non-empty message.
fn one_refusal(output: &Output, exit: ExitCode) -> TestResult<Value> {
    let documents = serde_json::Deserializer::from_slice(&output.stdout)
        .into_iter::<Value>()
        .collect::<Result<Vec<Value>, _>>()?;
    let [document] = documents.as_slice() else {
        return Err(format!(
            "{} documents on stdout: {}",
            documents.len(),
            String::from_utf8_lossy(&output.stdout)
        )
        .into());
    };
    assert!(
        output.stdout.ends_with(b"}\n"),
        "one document and a newline"
    );
    let envelope: RefusalEnvelope = serde_json::from_value(document.clone())?;
    assert_eq!(envelope.exit, exit, "{document}");
    assert_eq!(output.status.code(), Some(i32::from(exit.code())));
    let named = !envelope.errors.is_empty()
        || document["message"]
            .as_str()
            .is_some_and(|message| !message.is_empty());
    assert!(named, "no code and no message: {document}");
    Ok(document.clone())
}

#[test]
fn needs_operator_exit_prints_one_refusal_naming_its_cause() -> TestResult {
    let dir = TempDir::new()?;
    let home = TempDir::new()?;
    let output = eawf(
        dir.path(),
        home.path(),
        &["--json", "--no-input", "config", "edit"],
        &[],
    )?;
    let document = one_refusal(&output, ExitCode::NeedsOperator)?;
    assert_eq!(document["errors"], Value::Array(Vec::new()), "{document}");
    assert!(
        document["message"]
            .as_str()
            .is_some_and(|message| message.contains("--no-input")),
        "{document}"
    );
    assert_eq!(String::from_utf8_lossy(&output.stderr), "");
    Ok(())
}

#[test]
fn defect_prints_one_refusal_naming_its_cause() -> TestResult {
    // A file where the lint reads a folder is a failure no code names.
    let tree = TempDir::new()?;
    fs::create_dir(tree.path().join(".git"))?;
    fs::write(tree.path().join("crates"), "not a folder\n")?;
    let home = TempDir::new()?;

    let output = eawf(tree.path(), home.path(), &["--json", "lint"], &[])?;
    let document = one_refusal(&output, ExitCode::InternalError)?;
    assert_eq!(document["errors"], Value::Array(Vec::new()), "{document}");
    assert!(
        document["message"]
            .as_str()
            .is_some_and(|message| message.contains("crates")),
        "{document}"
    );
    assert_eq!(document["operation"], "lint");
    assert_eq!(String::from_utf8_lossy(&output.stderr), "");

    // Text mode keeps the cause on stderr and prints nothing on stdout.
    let output = eawf(tree.path(), home.path(), &["lint"], &[])?;
    assert_eq!(output.status.code(), Some(5));
    assert_eq!(String::from_utf8_lossy(&output.stdout), "");
    let text = String::from_utf8_lossy(&output.stderr);
    assert!(text.starts_with("error: "), "{text}");
    assert!(text.contains("crates"), "{text}");
    assert!(text.ends_with("exit_code: 5 (INTERNAL_ERROR)\n"), "{text}");
    Ok(())
}

#[cfg(unix)]
#[test]
fn internal_error_of_a_hub_call_prints_one_refusal_naming_its_cause() -> TestResult {
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::os::unix::net::UnixListener;

    use eawf_layout::Endpoint;
    use eawf_testkit::TestHome;
    use serde_json::json;

    let home = TestHome::new()?;
    let Endpoint::Socket(socket) = &home.roots().endpoint else {
        return Err("a test home has a socket".into());
    };
    if let Some(folder) = socket.parent() {
        fs::create_dir_all(folder)?;
    }
    let listener = UnixListener::bind(socket)?;
    // The connect ping is answered ready, the verb's own call with a
    // JSON-RPC internal error, which carries no refusal code.
    let hub = std::thread::spawn(move || -> Result<(), String> {
        let (stream, _) = listener.accept().map_err(|error| error.to_string())?;
        let mut writer = stream.try_clone().map_err(|error| error.to_string())?;
        for (index, line) in BufReader::new(stream).lines().enumerate() {
            let line = line.map_err(|error| error.to_string())?;
            let request: Value = serde_json::from_str(&line).map_err(|error| error.to_string())?;
            let answer = if index == 0 {
                json!({"jsonrpc": "2.0", "id": request["id"], "result": {"protocol": "1.0", "state": "ready"}})
            } else {
                json!({"jsonrpc": "2.0", "id": request["id"], "error": {"code": -32603, "message": "the writer stopped", "data": null}})
            };
            writeln!(writer, "{answer}").map_err(|error| error.to_string())?;
        }
        Ok(())
    });

    let output = eawf(home.path(), home.path(), &["--json", "hub", "ping"], &[])?;
    hub.join().map_err(|_| "the hub thread panicked")??;
    let document = one_refusal(&output, ExitCode::InternalError)?;
    assert_eq!(document["errors"], Value::Array(Vec::new()), "{document}");
    assert!(
        document["message"]
            .as_str()
            .is_some_and(|message| message.contains("the writer stopped")),
        "{document}"
    );
    Ok(())
}
