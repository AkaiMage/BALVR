use crate::openvrpaths;
use balvr_packets::FirewallRulesAction;
use std::{env, fs, path::Path, process::Command};

fn netsh_add_rule_command_string(rule_name: &str, program_path: &Path) -> String {
    format!(
        "advfirewall firewall add rule name=\"{}\" dir=in program=\"{}\" action=allow",
        rule_name,
        program_path.to_string_lossy()
    )
}

fn netsh_delete_rule_command_string(rule_name: &str) -> String {
    format!("advfirewall firewall delete rule name=\"{rule_name}\"")
}

// Errors:
// 1: firewall rule is already set
// 126: pkexec request dismissed
// other: command failed
pub fn firewall_rules(
    action: FirewallRulesAction,
    filesystem_layout: &balvr_filesystem::Layout,
) -> Result<(), i32> {
    let exit_status = if cfg!(target_os = "linux") {
        let action = if matches!(action, FirewallRulesAction::Add) {
            "add"
        } else {
            "remove"
        };
        // run as normal user since we use pkexec to sudo
        Command::new("bash")
            .arg(filesystem_layout.firewall_script())
            .arg(action)
            .status()
            .map_err(|_| -1)?
    } else {
        let script_dir = tempfile::tempdir().map_err(|_| -1)?;
        let script_path = script_dir.path().join("firewall.txt");
        let firewall_rules_script_content = if matches!(action, FirewallRulesAction::Add) {
            format!(
                "{}\n{}",
                netsh_add_rule_command_string(
                    "SteamVR BALVR vrserver",
                    &openvrpaths::steamvr_root_dir()
                        .map_err(|_| -1)?
                        .join("bin")
                        .join("win64")
                        .join("vrserver.exe")
                ),
                netsh_add_rule_command_string(
                    "SteamVR BALVR vrserver",
                    &openvrpaths::steamvr_root_dir()
                        .map_err(|_| -1)?
                        .join("bin")
                        .join("win32")
                        .join("vrserver.exe")
                ),
            )
        } else {
            // netsh deletes every rule with this name, which covers both the win64 and win32 rules
            netsh_delete_rule_command_string("SteamVR BALVR vrserver")
        };
        fs::write(&script_path, firewall_rules_script_content).map_err(|_| -1)?;

        // Elevate netsh directly; application paths in the script are not shell commands.
        let netsh = env::var_os("SystemRoot").ok_or(-1)?;
        let netsh = Path::new(&netsh).join("System32").join("netsh.exe");
        runas::Command::new(netsh)
            .arg("-f")
            .arg(&script_path)
            .gui(true) // UAC, if available
            .status()
            .map_err(|_| -1)?
    };

    if exit_status.success() {
        Ok(())
    } else {
        // No exit code when the process was killed by a signal
        Err(exit_status.code().unwrap_or(-1))
    }
}
