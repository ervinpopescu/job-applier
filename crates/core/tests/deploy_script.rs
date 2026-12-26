use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;
use tempfile::TempDir;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates dir")
        .parent()
        .expect("repo root")
        .to_path_buf()
}

fn script_path() -> PathBuf {
    repo_root().join("deploy/remote-deploy.sh")
}

fn write_executable(dir: &Path, name: &Path, body: &str) {
    let path = dir.join(name);
    fs::write(&path, body).unwrap();
    let mut perms = fs::metadata(&path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&path, perms).unwrap();
}

fn clear_local_git_env(cmd: &mut Command) {
    static LOCAL_GIT_VARS: OnceLock<Vec<String>> = OnceLock::new();
    let vars = LOCAL_GIT_VARS.get_or_init(|| {
        let out = Command::new("git")
            .args(["rev-parse", "--local-env-vars"])
            .output()
            .expect("list local git env vars");
        assert!(
            out.status.success(),
            "git rev-parse --local-env-vars failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect()
    });
    for key in vars {
        cmd.env_remove(key);
    }
}

fn git(cwd: &Path, args: &[&str]) -> String {
    let mut cmd = Command::new("git");
    clear_local_git_env(&mut cmd);
    let out = cmd
        .current_dir(cwd)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Test User")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test User")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {:?} failed in {}:\nstdout: {}\nstderr: {}",
        args,
        cwd.display(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

struct MockHarness {
    _tmp: TempDir,
    checkout_dir: PathBuf,
    mock_bin: PathBuf,
    log_file: PathBuf,
    initial_sha: String,
}

impl MockHarness {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let remote_dir = tmp.path().join("origin.git");
        let seed_dir = tmp.path().join("seed");
        let checkout_dir = tmp.path().join("deploy-checkout");
        let mock_bin = tmp.path().join("mock-bin");
        let log_file = tmp.path().join("calls.log");

        fs::create_dir_all(&mock_bin).unwrap();
        fs::create_dir_all(&seed_dir).unwrap();

        git(
            tmp.path(),
            &["init", "--bare", remote_dir.to_str().unwrap()],
        );
        git(&seed_dir, &["init", "-b", "main"]);
        fs::create_dir_all(seed_dir.join("frontend")).unwrap();
        fs::write(seed_dir.join("frontend/package.json"), "{}\n").unwrap();
        git(&seed_dir, &["add", "."]);
        git(&seed_dir, &["commit", "-m", "initial"]);
        git(
            &seed_dir,
            &["remote", "add", "origin", remote_dir.to_str().unwrap()],
        );
        git(&seed_dir, &["push", "-u", "origin", "main"]);
        let initial_sha = git(&seed_dir, &["rev-parse", "HEAD"]);

        git(
            tmp.path(),
            &[
                "clone",
                "-b",
                "main",
                remote_dir.to_str().unwrap(),
                checkout_dir.to_str().unwrap(),
            ],
        );

        let harness = Self {
            _tmp: tmp,
            checkout_dir,
            mock_bin,
            log_file,
            initial_sha,
        };
        harness.install_mocks("loaded", 0, true, true);
        harness
    }

    fn push_remote_commit(&self, filename: &str, content: &str) -> String {
        let work = self._tmp.path().join("seed");
        fs::write(work.join(filename), content).unwrap();
        git(&work, &["add", filename]);
        git(&work, &["commit", "-m", &format!("update {filename}")]);
        git(&work, &["push", "origin", "main"]);
        git(&work, &["rev-parse", "HEAD"])
    }

    fn install_mocks(&self, load_state: &str, show_exit: i32, service_active: bool, curl_ok: bool) {
        let log = self.log_file.display().to_string();

        write_executable(
            &self.mock_bin,
            Path::new("cargo"),
            &format!("#!/usr/bin/env bash\nprintf 'cargo %s\\n' \"$*\" >> '{log}'\n"),
        );
        write_executable(
            &self.mock_bin,
            Path::new("npm"),
            &format!("#!/usr/bin/env bash\nprintf 'npm (%s) %s\\n' \"$PWD\" \"$*\" >> '{log}'\n"),
        );
        let active_code = if service_active { 0 } else { 3 };
        write_executable(
            &self.mock_bin,
            Path::new("systemctl"),
            &format!(
                "#!/usr/bin/env bash\n\
                 printf 'systemctl %s\\n' \"$*\" >> '{log}'\n\
                 case \"$*\" in\n\
                   *' show '*) if [ {show_exit} -ne 0 ]; then exit {show_exit}; fi; printf '%s\\n' '{load_state}' ;;\n\
                   *' is-active '*) exit {active_code} ;;\n\
                   *' restart '*|*' status '*) exit 0 ;;\n\
                 esac\n"
            ),
        );
        let curl_code = if curl_ok { 0 } else { 22 };
        write_executable(
            &self.mock_bin,
            Path::new("curl"),
            &format!(
                "#!/usr/bin/env bash\n\
                 printf 'curl %s\\n' \"$*\" >> '{log}'\n\
                 exit {curl_code}\n"
            ),
        );
    }

    fn run_deploy(&self, extra_env: &[(&str, &str)]) -> Output {
        let path_env = format!(
            "{}:{}",
            self.mock_bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let mut cmd = Command::new("bash");
        clear_local_git_env(&mut cmd);
        cmd.arg(script_path())
            .env("PATH", path_env)
            .env("DEPLOY_HEALTH_ATTEMPTS", "2")
            .env("DEPLOY_HEALTH_SLEEP", "0");
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        cmd.output().expect("execute deploy script")
    }

    fn calls(&self) -> String {
        fs::read_to_string(&self.log_file).unwrap_or_default()
    }
}

#[test]
fn fails_closed_when_target_is_missing_or_compose() {
    let h = MockHarness::new();

    for target in ["", "compose", "unknown"] {
        let out = h.run_deploy(&[
            ("DEPLOY_TARGET", target),
            ("DEPLOY_PATH", h.checkout_dir.to_str().unwrap()),
            ("DEPLOY_SHA", &h.initial_sha),
        ]);
        assert!(
            !out.status.success(),
            "expected failure for target '{target}'"
        );
    }
    assert!(h.calls().is_empty());
}

#[test]
fn preflight_blocks_dirty_checkout_and_wrong_branch_before_fetch() {
    let h = MockHarness::new();
    let remote_sha = h.push_remote_commit("README.md", "next\n");

    // Dirty working tree must fail without resetting or mutating HEAD.
    fs::write(h.checkout_dir.join("dirty.txt"), "keep me\n").unwrap();
    let out = h.run_deploy(&[
        ("DEPLOY_TARGET", "systemd"),
        ("DEPLOY_PATH", h.checkout_dir.to_str().unwrap()),
        ("DEPLOY_SHA", &remote_sha),
    ]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("uncommitted changes"));
    assert_eq!(
        fs::read_to_string(h.checkout_dir.join("dirty.txt")).unwrap(),
        "keep me\n"
    );
    assert_eq!(git(&h.checkout_dir, &["rev-parse", "HEAD"]), h.initial_sha);
    assert!(h.calls().is_empty());

    // Wrong branch must fail before fetching or mutating HEAD.
    fs::remove_file(h.checkout_dir.join("dirty.txt")).unwrap();
    git(&h.checkout_dir, &["checkout", "-b", "feature/other"]);
    let out = h.run_deploy(&[
        ("DEPLOY_TARGET", "systemd"),
        ("DEPLOY_PATH", h.checkout_dir.to_str().unwrap()),
        ("DEPLOY_SHA", &remote_sha),
    ]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("expected 'main'"));
    assert_eq!(git(&h.checkout_dir, &["rev-parse", "HEAD"]), h.initial_sha);
    assert!(h.calls().is_empty());
}

#[test]
fn preflight_blocks_unloaded_or_unreachable_systemd_before_checkout_mutation() {
    let h = MockHarness::new();
    let remote_sha = h.push_remote_commit("README.md", "next\n");

    // Non-loaded unit fails preflight before checkout mutation.
    h.install_mocks("not-found", 0, false, true);
    let out = h.run_deploy(&[
        ("DEPLOY_TARGET", "systemd"),
        ("DEPLOY_PATH", h.checkout_dir.to_str().unwrap()),
        ("DEPLOY_SHA", &remote_sha),
    ]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("not loaded"));
    assert_eq!(git(&h.checkout_dir, &["rev-parse", "HEAD"]), h.initial_sha);

    // Unreachable systemd user bus (systemctl --user show exits non-zero) fails closed.
    h.install_mocks("loaded", 1, false, true);
    let out = h.run_deploy(&[
        ("DEPLOY_TARGET", "systemd"),
        ("DEPLOY_PATH", h.checkout_dir.to_str().unwrap()),
        ("DEPLOY_SHA", &remote_sha),
    ]);
    assert!(!out.status.success());
    assert_eq!(git(&h.checkout_dir, &["rev-parse", "HEAD"]), h.initial_sha);
}

#[test]
fn refuses_diverged_local_commit_without_resetting() {
    let h = MockHarness::new();
    let remote_sha = h.push_remote_commit("remote.txt", "remote\n");

    fs::write(h.checkout_dir.join("local.txt"), "local\n").unwrap();
    git(&h.checkout_dir, &["add", "local.txt"]);
    git(&h.checkout_dir, &["commit", "-m", "local diverged"]);
    let local_sha = git(&h.checkout_dir, &["rev-parse", "HEAD"]);

    let out = h.run_deploy(&[
        ("DEPLOY_TARGET", "systemd"),
        ("DEPLOY_PATH", h.checkout_dir.to_str().unwrap()),
        ("DEPLOY_SHA", &remote_sha),
    ]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("fast-forward"));
    assert_eq!(git(&h.checkout_dir, &["rev-parse", "HEAD"]), local_sha);
    assert!(h.calls().contains("systemctl --user show"));
    assert!(!h.calls().contains("cargo build"));
}

#[test]
fn fast_forwards_to_exact_ci_sha_and_checks_internal_loopback_health() {
    let h = MockHarness::new();
    let target_sha = h.push_remote_commit("step1.txt", "one\n");
    let newer_sha = h.push_remote_commit("step2.txt", "two\n");
    assert_ne!(target_sha, newer_sha);

    let out = h.run_deploy(&[
        ("DEPLOY_TARGET", "systemd"),
        ("DEPLOY_PATH", h.checkout_dir.to_str().unwrap()),
        ("DEPLOY_SHA", &target_sha),
    ]);
    assert!(
        out.status.success(),
        "deploy failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(git(&h.checkout_dir, &["rev-parse", "HEAD"]), target_sha);

    let calls = h.calls();
    assert!(calls.contains("cargo build --release --bin job-applier"));
    assert!(calls.contains(") ci\n"));
    assert!(calls.contains(") run build\n"));
    assert!(calls.contains("systemctl --user restart job-applier.service"));
    assert!(calls.contains("http://127.0.0.1:8000/api/health/internal"));
}

#[test]
fn fails_when_internal_loopback_health_never_recovers() {
    let h = MockHarness::new();
    let target_sha = h.push_remote_commit("step1.txt", "one\n");
    h.install_mocks("loaded", 0, true, false);

    let out = h.run_deploy(&[
        ("DEPLOY_TARGET", "systemd"),
        ("DEPLOY_PATH", h.checkout_dir.to_str().unwrap()),
        ("DEPLOY_SHA", &target_sha),
    ]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("health verification failed"));
}

#[test]
fn workflow_and_script_forbid_git_reset_and_require_explicit_opt_in() {
    let ci = fs::read_to_string(repo_root().join(".github/workflows/ci.yml")).unwrap();
    let script = fs::read_to_string(script_path()).unwrap();

    assert!(!ci
        .lines()
        .any(|l| !l.trim_start().starts_with('#') && l.contains("git reset")));
    assert!(!script
        .lines()
        .any(|l| !l.trim_start().starts_with('#') && l.contains("git reset")));
    assert!(ci.contains("vars.DEPLOY_TARGET == 'systemd'"));
    assert!(ci.contains("DEPLOY_SHA"));
}

#[test]
fn ignores_inherited_local_git_env_vars() {
    if std::env::var_os("DEPLOY_SCRIPT_GIT_ENV_CHILD").is_some() {
        let h = MockHarness::new();
        let target_sha = h.push_remote_commit("step1.txt", "one\n");
        let out = h.run_deploy(&[
            ("DEPLOY_TARGET", "systemd"),
            ("DEPLOY_PATH", h.checkout_dir.to_str().unwrap()),
            ("DEPLOY_SHA", &target_sha),
        ]);
        assert!(
            out.status.success(),
            "deploy failed with inherited git env:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(git(&h.checkout_dir, &["rev-parse", "HEAD"]), target_sha);
        return;
    }

    let tmp_repo = tempfile::tempdir().unwrap();
    git(tmp_repo.path(), &["init", "-b", "main"]);
    let config_path = tmp_repo.path().join(".git/config");
    let config_before = fs::read(&config_path).unwrap();
    let bare_before = git(tmp_repo.path(), &["config", "--bool", "core.bare"]);
    assert_eq!(bare_before, "false");

    let out = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "ignores_inherited_local_git_env_vars",
            "--nocapture",
        ])
        .env("DEPLOY_SCRIPT_GIT_ENV_CHILD", "1")
        .env("GIT_DIR", tmp_repo.path().join(".git"))
        .env("GIT_INDEX_FILE", tmp_repo.path().join(".git/index"))
        .output()
        .expect("re-exec regression test");

    let config_after = fs::read_to_string(&config_path).unwrap();
    let config_before = String::from_utf8(config_before).unwrap();
    assert_eq!(
        config_after, config_before,
        "inherited GIT_DIR/GIT_INDEX_FILE mutated temp repo config"
    );
    assert!(
        out.status.success(),
        "child failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        git(tmp_repo.path(), &["config", "--bool", "core.bare"]),
        "false"
    );
}
