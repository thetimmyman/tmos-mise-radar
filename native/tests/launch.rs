use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

#[test]
fn installed_supervisor_owns_the_result_even_if_it_fails() {
    let folder = tempfile::tempdir().unwrap();
    let plugin = folder.path();
    let service = include_str!("../../Service.qml");
    let entry = service
        .split("Qt.resolvedUrl(\"./")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    fs::copy(format!("../{entry}"), plugin.join(entry)).unwrap();
    let native = plugin.join("mise-supervisor");
    fs::write(&native, "#!/bin/sh\nprintf '%s\\n' \"$@\"\nexit 124\n").unwrap();
    fs::set_permissions(native, fs::Permissions::from_mode(0o755)).unwrap();
    let mut command = if service.contains("root.python3Path,") {
        let mut c = Command::new("/usr/bin/python3");
        c.args(["-I", "-S", "-B"]).arg(plugin.join(entry));
        c
    } else {
        Command::new(plugin.join(entry))
    };
    let args = ["5", "1024", "0.1", "/usr/bin/mise", "--", "--version"];
    let result = command.args(args).output().unwrap();
    assert_eq!(result.status.code(), Some(124), "native result was lost");
    assert_eq!(result.stdout, format!("{}\n", args.join("\n")).as_bytes());
}

#[test]
fn rejects_invalid_limits_paths_and_commands_before_spawning() {
    for (seconds, path, args, expected) in [
        ("NaN", "/usr/bin/mise", vec!["--version"], 2),
        ("5", "/usr/bin/../bin/mise", vec!["--version"], 126),
        ("5", "/bin/mise", vec!["--version"], 126),
        ("5", "/usr/bin/mise", vec!["upgrade", "--bump", "-i"], 2),
        ("5", "/usr/bin/mise", vec!["use", "fake"], 2),
    ] {
        let result = Command::new(env!("CARGO_BIN_EXE_mise-supervisor"))
            .args([seconds, "1024", "0.1", path, "--"])
            .args(args)
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(expected));
        assert!(result.stdout.is_empty() && result.stderr.len() <= 200);
    }
}
