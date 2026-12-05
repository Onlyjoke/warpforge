use std::path::Path;
use std::process::Stdio;

use tokio::process::Command;

use crate::external_mcp::config::Check;

pub(super) fn command(check: &Check, root: &Path) -> Option<Command> {
    if !cfg!(target_os = "macos") || !check.env.is_empty() {
        return None;
    }
    let program = check.program.canonicalize().ok()?;
    let executable = program.to_str()?;
    let root = root.to_str()?;
    let literal = |value: &str| serde_json::to_string(value).ok();
    let node_test = program.file_name().is_some_and(|name| name == "node")
        && check.args.first().is_some_and(|arg| arg == "--test");
    let npm_test = check.program.file_name().is_some_and(|name| name == "npm")
        && check.args.first().is_some_and(|arg| arg == "test");
    if npm_test
        || (node_test && check.args.get(1).map(String::as_str) != Some("--test-reporter=tap"))
    {
        return None;
    }
    let profile = format!(
        r#"(version 1)
        (deny default)
        (allow process-fork process-exec)
        (allow sysctl-read (sysctl-name-regex #"^hw[.]")
            (sysctl-name "kern.osrelease") (sysctl-name "kern.osversion")
            (sysctl-name "kern.ostype") (sysctl-name "kern.version")
            (sysctl-name "kern.hostname"))
        (allow mach-lookup (global-name "com.apple.system.logger"))
        (allow file-read-metadata (literal "/") (literal "/private") (literal "/private/tmp"))
        (allow file-read* (literal "/") (subpath "/usr/bin") (subpath "/usr/lib")
            (subpath "/usr/share") (subpath "/bin") (subpath "/System")
            (literal "/dev/null") (literal "/dev/urandom") (literal "/private/etc/localtime")
            (literal "/private/etc/passwd") (literal {executable}))
        (allow file-read* file-write* (subpath {root}))
        (deny file-write* (subpath {git}))
        "#,
        root = literal(root)?,
        executable = literal(executable)?,
        git = literal(&format!("{root}/checkout/.git"))?,
    );
    let mut command = Command::new("/usr/bin/sandbox-exec");
    command
        .args(["-p", &profile])
        .arg(program)
        .args(&check.args)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", format!("{root}/home"))
        .env("TMPDIR", format!("{root}/tmp"))
        .env("XDG_CONFIG_HOME", format!("{root}/home"))
        .env("XDG_CACHE_HOME", format!("{root}/home"))
        .env("LANG", "C")
        .current_dir(format!("{root}/checkout"))
        .stdin(Stdio::null())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    Some(command)
}
