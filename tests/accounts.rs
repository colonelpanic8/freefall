#![cfg(target_os = "linux")]
//! Exercise the installed CLI interface without contacting Codex or a real keyring.
use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Command};

use anyhow::Result;
use serde_json::json;

const WORK: &str = "c5a7d0fd-a11d-471f-97ce-748e5f2d6bf4";
const OTHER: &str = "02239ff1-e46a-4c09-92e6-61e81f41b967";

fn freefall(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_freefall"));
    cmd.env_clear()
        .current_dir(root)
        .env("HOME", root)
        .env("PATH", root)
        .env("CODEX_HOME", root.join(".codex"))
        .env("FREEFALL_ACCESS_TOKEN", "ambient-fixture")
        .env("FREEFALL_ACCOUNT_ID", "ambient-id")
        .env("OPENAI_API_KEY", "ambient-key")
        .arg("--login");
    cmd
}

#[test]
fn profile_login_uses_only_the_requested_home_and_executable() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let config = root.join(".config/freefall");
    let store = root.join(".local/share/freefall/accounts");
    let original = root.join(".codex");
    let custom = root.join("codex custom ' login");
    fs::create_dir_all(&config)?;
    fs::create_dir_all(&original)?;
    fs::write(original.join("auth.json"), "untouched")?;
    for id in [WORK, OTHER] {
        fs::create_dir_all(store.join(id))?;
        fs::set_permissions(store.join(id), fs::Permissions::from_mode(0o700))?;
    }
    fs::set_permissions(&store, fs::Permissions::from_mode(0o700))?;
    let settings = |cli: serde_json::Value| {
        fs::write(
            config.join("accounts.json"),
            json!({
                "selected": WORK, "profiles": [
                    {"id":WORK, "name":"Work"}, {"id":OTHER, "name":"Personal"}
                ], "cli":cli,
            })
            .to_string(),
        )
    };
    settings(json!({"Custom": custom}))?;
    // The wrong helper should never be invoked for a custom profile login.
    fs::write(
        root.join("codex"),
        "#!/bin/sh\necho wrong > \"$HOME/wrong\"\nexit 1\n",
    )?;
    fs::set_permissions(root.join("codex"), fs::Permissions::from_mode(0o700))?;
    fs::write(
        &custom,
        r#"#!/bin/sh
set -eu
test "$PWD" = "$CODEX_HOME"
test -z "${FREEFALL_ACCESS_TOKEN-}${FREEFALL_ACCOUNT_ID-}${OPENAI_API_KEY-}"
test "$1" = "-c" && test "$2" = 'cli_auth_credentials_store="file"' && test "$3" = login
umask 077
echo '{"tokens":{"access_token":"profile-fixture","account_id":"test-profile-id"}}' > "$CODEX_HOME/auth.json"
"#,
    )?;
    fs::set_permissions(&custom, fs::Permissions::from_mode(0o700))?;
    let result = freefall(root).output()?;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    for output in [result.stdout, result.stderr] {
        let output = String::from_utf8_lossy(&output);
        for secret in ["profile-fixture", "test-profile-id", "ambient-fixture"] {
            assert!(!output.contains(secret));
        }
    }
    assert!(store.join(WORK).join("auth.json").exists());
    assert!(!store.join(OTHER).join("auth.json").exists());
    assert!(!root.join("wrong").exists());

    settings(json!("System"))?;
    fs::rename(&custom, root.join("codex"))?;
    let result = freefall(root).args(["--account", "personal"]).output()?;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(store.join(OTHER).join("auth.json").exists());
    assert!(
        fs::read_to_string(config.join("accounts.json"))?
            .contains(&format!(r#""selected":"{WORK}""#))
    );
    assert_eq!(fs::read_to_string(original.join("auth.json"))?, "untouched");

    // A successful exit with no credentials must not verify against an
    // inherited token, a different profile or a system app-server.
    fs::remove_file(store.join(WORK).join("auth.json"))?;
    fs::write(root.join("codex"), "#!/bin/sh\nexit 0\n")?;
    for id in [WORK, "unknown", "Work"] {
        let result = freefall(root).args(["--account", id]).output()?;
        assert!(!result.status.success());
    }
    assert_eq!(fs::read_to_string(original.join("auth.json"))?, "untouched");
    Ok(())
}

#[test]
fn signaling_resolver_requires_explicit_switch_back_to_system() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let config = tmp.path().join(".config/freefall");
    let home = tmp.path().join(".local/share/freefall/accounts").join(WORK);
    fs::create_dir_all(&config)?;
    fs::create_dir_all(&home)?;
    for dir in [&home, home.parent().unwrap()] {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    fs::write(
        config.join("accounts.json"),
        json!({
            "selected":WORK, "profiles":[{"name":"Work","id":WORK}], "cli":"Managed"
        })
        .to_string(),
    )?;

    // Probe uses signaling's resolver. Invalid header characters prevent any
    // HTTP client from being created, even if the wrong identity is chosen.
    let probe = |args: &[&str]| -> Result<String> {
        let out = Command::new(env!("CARGO_BIN_EXE_freefall"))
            .env_clear()
            .env("HOME", tmp.path())
            .env("PATH", tmp.path())
            .env("FREEFALL_ACCESS_TOKEN", "invalid\nfixture")
            .env("FREEFALL_ACCOUNT_ID", "ambient-example")
            .arg("--probe")
            .args(args)
            .output()?;
        assert!(out.status.success());
        let body = String::from_utf8(out.stdout)?;
        assert!(!body.contains("wham/usage") && !body.contains("tbo/primary"));
        Ok(body)
    };
    let missing = probe(&[])?;
    assert!(missing.contains("Sign in") && !missing.contains("ambient-example"));
    fs::write(
        home.join("auth.json"),
        json!({"tokens":{
            "access_token":"invalid\nprofile","account_id":"work-example"
        }})
        .to_string(),
    )?;
    fs::set_permissions(home.join("auth.json"), fs::Permissions::from_mode(0o600))?;
    for args in [&[][..], &["--account", "Work"]] {
        let out = probe(args)?;
        assert!(out.contains("work-example") && !out.contains("ambient-example"));
    }
    assert!(probe(&["--account", "system"])?.contains("ambient-example"));
    Ok(())
}
