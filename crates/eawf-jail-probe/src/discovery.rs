//! The check that tells why Windows PowerShell found no command: when an
//! attempt of [`Kind::WindowsPowerShell`] fails with a command "not
//! recognized", the probe runs one more Windows PowerShell process that
//! uses .NET and the core cmdlets only, so it runs whatever broke the
//! module search, and appends the one line it prints to the attempt's
//! output.

use crate::matrix::Kind;

/// The text Windows PowerShell prints for a command it did not find.
const NOT_RECOGNIZED: &str = "is not recognized";

/// The check's script. `Join-Path`, `Get-Location` and every other
/// cmdlet outside the core snap-in come from the modules whose discovery
/// is in question, so the script reaches the file system through .NET.
const SCRIPT: &str = concat!(
    "$m = [IO.Path]::Combine($PSHOME, 'Modules'); ",
    "try { $d = [IO.Directory]::GetDirectories($m).Length } ",
    "catch { $d = $_.Exception.GetType().FullName }; ",
    "try { $l = @(Get-Module -ListAvailable -ErrorAction Stop).Count } ",
    "catch { $l = $_.Exception.GetType().FullName + ': ' + $_.Exception.Message }; ",
    "try { Import-Module ([IO.Path]::Combine($m, 'Microsoft.PowerShell.Management', ",
    "'Microsoft.PowerShell.Management.psd1')) -ErrorAction Stop; $i = 'ok' } ",
    "catch { $i = $_.Exception.GetType().FullName + ': ' + $_.Exception.Message }; ",
    "[Console]::Out.WriteLine((",
    "'PSHOME={0}; PSModulePath={1}; cwd={2}; modules={3}; list-available={4}; import={5}' ",
    "-f $PSHOME, $env:PSModulePath, [Environment]::CurrentDirectory, $d, $l, $i",
    ") -replace '\\s+', ' ')",
);

/// Returns the script of the check an attempt of `kind` that exited
/// `exit` and printed `output` calls for: one when a Windows PowerShell
/// attempt exited non-zero naming a command not recognized, else `None`.
pub fn check(kind: Kind, exit: Option<i32>, output: &str) -> Option<&'static str> {
    let failed = matches!(exit, Some(code) if code != 0);
    (kind == Kind::WindowsPowerShell && failed && output.contains(NOT_RECOGNIZED)).then_some(SCRIPT)
}

#[cfg(test)]
mod tests {
    use super::check;
    use crate::matrix::Kind;

    const NOT_FOUND: &str = "The term 'Set-Content' is not recognized as the name of a cmdlet";

    #[test]
    fn discovery_check_runs_only_after_a_windows_powershell_command_not_recognized() {
        assert!(check(Kind::WindowsPowerShell, Some(1), NOT_FOUND).is_some());
        assert!(check(Kind::WindowsPowerShell, Some(-1), NOT_FOUND).is_some());
        assert_eq!(check(Kind::WindowsPowerShell, Some(0), NOT_FOUND), None);
        assert_eq!(check(Kind::WindowsPowerShell, None, NOT_FOUND), None);
        assert_eq!(
            check(Kind::WindowsPowerShell, Some(1), "Access is denied"),
            None
        );
        assert_eq!(check(Kind::WindowsPowerShell, Some(1), ""), None);
        for kind in [
            Kind::Pwsh,
            Kind::Cmd,
            Kind::Git,
            Kind::NodeEval,
            Kind::Probe,
        ] {
            assert_eq!(check(kind, Some(1), NOT_FOUND), None, "{kind:?}");
        }
    }

    #[test]
    fn discovery_check_script_prints_one_line_of_every_cause_through_net_and_core_cmdlets() {
        let script = check(Kind::WindowsPowerShell, Some(1), NOT_FOUND).unwrap_or_default();
        for part in [
            "$PSHOME",
            "$env:PSModulePath",
            "[Environment]::CurrentDirectory",
            "[IO.Directory]::GetDirectories($m).Length",
            "Get-Module -ListAvailable -ErrorAction Stop",
            "'Microsoft.PowerShell.Management.psd1')) -ErrorAction Stop",
            "$_.Exception.GetType().FullName",
            "[Console]::Out.WriteLine(",
        ] {
            assert!(script.contains(part), "{part}");
        }
        for absent in [
            "Join-Path",
            "Get-Location",
            "Get-ChildItem",
            "Write-Output",
            "Write-Host",
            "\"",
            "\n",
        ] {
            assert!(!script.contains(absent), "{absent:?}");
        }
    }
}
