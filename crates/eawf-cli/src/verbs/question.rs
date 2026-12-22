//! `eawf question`: show, list and reply to questions.

#![expect(
    dead_code,
    reason = "the reply handler that reads its arguments is not built yet"
)]

use std::fs::File;
use std::io::Write as _;
use std::path::PathBuf;

use clap::{Args, Subcommand};
use eawf_model::error::{OkStatus, SuccessEnvelope, render_json};
use eawf_model::question_read::{QuestionReadParams, Render};
use serde_json::json;

use super::{DEV5, Invocation, not_built};
use crate::cli::{print_envelope, print_text};
use crate::hub_call::{self, Hub};
use crate::usage::Failure;

/// The verbs of `eawf question`.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Print a question set or one question.
    Show(Show),
    /// List the open questions.
    List,
    /// Answer a question set or one question.
    Reply(Reply),
}

/// Arguments of `eawf question show`.
#[derive(Debug, Args)]
pub struct Show {
    /// The question set's or question's key.
    #[arg(value_name = "QSET or ACT")]
    pub key: String,

    /// The rendering to print.
    #[arg(long, value_name = "FORMAT", value_parser = ["text", "json", "md", "html", "claude-ask", "mcp-form"])]
    pub render: Option<String>,

    /// Print why each question is asked.
    #[arg(long)]
    pub explain: bool,

    /// Write to this file instead of stdout.
    #[arg(long, value_name = "path")]
    pub out: Option<PathBuf>,
}

/// Arguments of `eawf question reply`.
#[derive(Debug, Args)]
pub struct Reply {
    /// The question set's or question's key.
    #[arg(value_name = "QSET or ACT")]
    pub key: String,

    /// The option to pick.
    #[arg(long, value_name = "OPTION")]
    pub pick: Option<String>,

    /// A custom option to add.
    #[arg(long, value_name = "TEXT")]
    pub add: Option<String>,

    /// A free note to attach.
    #[arg(long, value_name = "TEXT")]
    pub note: Option<String>,

    /// Pick every recommended option.
    #[arg(long)]
    pub all_recommended: bool,

    /// An option the bulk pick leaves out.
    #[arg(long, value_name = "OPTION")]
    pub except: Option<String>,

    /// The set revision the answer is for.
    #[arg(long, value_name = "N")]
    pub rev: Option<String>,
}

/// Runs `eawf question` and its verbs: `show` and `list` send
/// `question.read`.
///
/// # Errors
///
/// Returns the failures of the hub call, a defect when the `--out` file
/// cannot be written, and the usage error of `reply`, which this build
/// does not hold.
pub fn handle(command: Command, invocation: &Invocation) -> Result<(), Failure> {
    match command {
        Command::Show(args) => show(args, invocation),
        Command::List => {
            let repo = hub_call::repository(invocation)?;
            let params = QuestionReadParams {
                cwd: repo.main_root,
                key: None,
                status: None,
                render: Render::default(),
                explain: false,
            };
            Hub::connect(invocation)?.finish("question.read", &params, hub_call::question_text)
        }
        Command::Reply(_) => Err(not_built(invocation, DEV5).into()),
    }
}

/// Runs `eawf question show`, printing on stdout or into the `--out` file.
fn show(args: Show, invocation: &Invocation) -> Result<(), Failure> {
    // clap admits only the values of the closed set, each a `Render` name.
    let render = match args.render {
        Some(name) => serde_json::from_value(json!(name))
            .map_err(|error| Failure::Defect(format!("render {name}: {error}")))?,
        None => Render::default(),
    };
    let repo = hub_call::repository(invocation)?;
    let params = QuestionReadParams {
        cwd: repo.main_root,
        key: Some(args.key),
        status: None,
        render,
        explain: args.explain,
    };
    let mut hub = Hub::connect(invocation)?;
    let Some(out) = args.out else {
        return hub.finish("question.read", &params, hub_call::question_text);
    };
    let answer = hub.ask("question.read", &params)?;
    let defect = |error: std::io::Error| Failure::Defect(format!("{}: {error}", out.display()));
    let mut file = File::create(&out).map_err(defect)?;
    if invocation.json {
        let envelope = SuccessEnvelope {
            status: OkStatus::Ok,
            operation: invocation.verb.clone(),
            result: &answer,
        };
        let text = render_json(&envelope).map_err(|error| Failure::Defect(error.to_string()))?;
        writeln!(file, "{text}").map_err(defect)?;
        print_envelope(&invocation.verb, json!({ "out": out }))
    } else {
        hub_call::question_text(&answer, &mut file).map_err(defect)?;
        print_text(&format!("wrote {}\n", out.display()));
        Ok(())
    }
}
