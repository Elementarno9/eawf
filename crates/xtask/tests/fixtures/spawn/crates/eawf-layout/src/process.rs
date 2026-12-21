//! The builder itself, the one file allowed to create a command.

pub fn command(program: &str) -> std::process::Command {
    std::process::Command::new(program)
}
