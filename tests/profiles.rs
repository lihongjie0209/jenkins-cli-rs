use std::{
    path::Path,
    process::{Command, Output},
};

fn cli(config: &Path, args: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_jenkins"));
    for name in [
        "JENKINS_URL",
        "JENKINS_PROFILE",
        "JENKINS_USER_ID",
        "JENKINS_API_TOKEN",
        "JENKINS_CLI_CONFIG",
    ] {
        command.env_remove(name);
    }
    command
        .arg("--config")
        .arg(config)
        .args(args)
        .output()
        .unwrap()
}

fn ok(config: &Path, args: &[&str]) -> String {
    let output = cli(config, args);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn manages_current_default_previous_and_per_command_profiles() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.toml");
    ok(
        &config,
        &[
            "profile",
            "add",
            "dev",
            "--url",
            "http://localhost:8080",
            "--default",
        ],
    );
    ok(
        &config,
        &[
            "profile",
            "add",
            "prod",
            "--url",
            "https://ci.example",
            "--activate",
        ],
    );
    assert_eq!(ok(&config, &["profile", "current"]), "prod\n");
    assert_eq!(
        ok(&config, &["--profile", "dev", "profile", "current"]),
        "dev\n"
    );
    assert_eq!(ok(&config, &["profile", "current"]), "prod\n");
    ok(&config, &["profile", "use", "dev"]);
    ok(&config, &["profile", "use", "-"]);
    assert_eq!(ok(&config, &["profile", "current"]), "prod\n");
    ok(&config, &["profile", "unset-current"]);
    assert_eq!(ok(&config, &["profile", "current"]), "dev\n");
}

#[test]
fn renaming_updates_references_and_removal_requires_force() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.toml");
    ok(
        &config,
        &[
            "profile",
            "add",
            "dev",
            "--url",
            "http://localhost",
            "--activate",
            "--default",
        ],
    );
    ok(&config, &["profile", "rename", "dev", "local"]);
    assert_eq!(ok(&config, &["profile", "current"]), "local\n");
    assert!(
        !cli(&config, &["profile", "remove", "local"])
            .status
            .success()
    );
    ok(&config, &["profile", "remove", "local", "--force"]);
    assert_eq!(ok(&config, &["profile", "list", "--json"]), "[]\n");
}

#[test]
fn profile_show_never_resolves_or_copies_credential_values() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.toml");
    let token = dir.path().join("token");
    std::fs::write(&token, "secret-that-must-not-leak").unwrap();
    ok(
        &config,
        &[
            "profile",
            "add",
            "dev",
            "--url",
            "http://localhost",
            "--user",
            "admin",
            "--token-file",
            token.to_str().unwrap(),
            "--activate",
        ],
    );
    let shown = ok(&config, &["profile", "show"]);
    assert!(!shown.contains("secret-that-must-not-leak"));
    assert!(
        !std::fs::read_to_string(config)
            .unwrap()
            .contains("secret-that-must-not-leak")
    );
}

#[test]
fn concurrent_profile_updates_do_not_lose_entries() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.toml");
    let workers: Vec<_> = (0..8)
        .map(|i| {
            let config = config.clone();
            std::thread::spawn(move || {
                ok(
                    &config,
                    &[
                        "profile",
                        "add",
                        &format!("p{i}"),
                        "--url",
                        "http://localhost",
                    ],
                );
            })
        })
        .collect();
    for worker in workers {
        worker.join().unwrap();
    }
    let entries: serde_json::Value =
        serde_json::from_str(&ok(&config, &["profile", "list", "--json"])).unwrap();
    assert_eq!(entries.as_array().unwrap().len(), 8);
}

#[test]
fn profile_flags_work_after_typed_subcommands_without_changing_current() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.toml");
    ok(
        &config,
        &[
            "profile",
            "add",
            "dev",
            "--url",
            "http://localhost",
            "--activate",
        ],
    );
    ok(
        &config,
        &["profile", "add", "prod", "--url", "https://ci.example"],
    );
    assert_eq!(
        ok(&config, &["profile", "current", "--profile", "prod"]),
        "prod\n"
    );
    assert_eq!(ok(&config, &["profile", "current"]), "dev\n");
}

#[test]
fn profile_tls_and_proxy_references_roundtrip_without_reading_private_keys() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.toml");
    let cert = dir.path().join("future-client.pem");
    let key = dir.path().join("future-client.key");
    ok(
        &config,
        &[
            "profile",
            "add",
            "dev",
            "--url",
            "https://localhost",
            "--client-cert",
            cert.to_str().unwrap(),
            "--client-key",
            key.to_str().unwrap(),
            "--proxy",
            "http://proxy.example:3128",
            "--known-hosts",
            "isolated-known-hosts",
        ],
    );
    let output = ok(&config, &["profile", "show", "dev"]);
    assert!(output.contains("future-client.pem"));
    assert!(output.contains("future-client.key"));
    assert!(output.contains("http://proxy.example:3128"));
    assert!(output.contains("isolated-known-hosts"));
}

#[test]
fn profiles_reject_inline_proxy_credentials_before_writing_config() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.toml");
    let output = cli(
        &config,
        &[
            "profile",
            "add",
            "dev",
            "--url",
            "http://localhost",
            "--proxy",
            "http://user:super-secret@proxy.example:3128",
        ],
    );
    assert!(!output.status.success());
    assert!(!String::from_utf8_lossy(&output.stderr).contains("super-secret"));
    assert!(!config.exists());
}

#[test]
fn local_profile_management_ignores_incomplete_remote_authentication_environment() {
    let dir = tempfile::tempdir().unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_jenkins"));
    command
        .env("JENKINS_USER_ID", "orphan-user")
        .env_remove("JENKINS_API_TOKEN")
        .arg("--config")
        .arg(dir.path().join("config.toml"))
        .args(["profile", "list", "--json"]);
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"[]\n");
}
