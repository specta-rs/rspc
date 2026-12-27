#![cfg(unix)]
#![allow(clippy::unwrap_used)]

use std::{
    fs,
    io::Read,
    net::TcpStream,
    os::unix::fs::symlink,
    path::Path,
    process::{Child, Command},
    thread,
    time::{Duration, Instant},
};

const CLI: &str = env!("CARGO_BIN_EXE_cargo-rspc");
const SOURCE: &str = include_str!("fixture/src/main.rs");

struct Dev(Child);

impl Drop for Dev {
    fn drop(&mut self) {
        let _ = Command::new("kill").arg(self.0.id().to_string()).status();
        let _ = self.0.wait();
    }
}

fn response(dir: &Path) -> String {
    let mut reply = String::new();
    if let Ok(addr) = fs::read_to_string(dir.join("address"))
        && let Ok(mut stream) = TcpStream::connect(addr)
    {
        let _ = stream.read_to_string(&mut reply);
    }
    reply
}

#[test]
fn check_and_restart() {
    // Keep the relative rspc dependency, but edit a private copy of the app.
    let project = tempfile::tempdir_in("tests").unwrap();
    let dir = project.path();
    let target = Path::new(CLI).parent().unwrap().join("fixture-target");
    fs::copy("tests/fixture/Cargo.toml", dir.join("Cargo.toml")).unwrap();
    fs::create_dir(dir.join("src")).unwrap();
    let edit = |source: &str| fs::write(dir.join("src/main.rs"), source).unwrap();
    edit(SOURCE);

    let server = dir.join("server");
    let binary = target.join("debug/fixture");
    symlink(&binary, &server).unwrap();
    let run = |mode: &str| {
        let mut cmd = Command::new(CLI);
        cmd.current_dir(dir)
            .env("CARGO_TARGET_DIR", &target)
            .args(["rspc", mode, "out"]);
        if mode == "dev" {
            cmd.args(["--watch", "src", "--server", "server"]);
        }
        cmd.args(["--", "cargo", "run", "--quiet", "--", "generate"]);
        cmd
    };
    let check = || run("check").output().unwrap();
    let out = dir.join("out");
    let missing = check();
    let errors = String::from_utf8_lossy(&missing.stderr);
    assert!(
        !missing.status.success() && errors.contains("missing out/api.ts"),
        "{errors}"
    );
    assert!(!out.exists() && !dir.join("address").exists());

    let log = dir.join("log");
    let wait = |condition: &dyn Fn() -> bool| {
        let start = Instant::now();
        while !condition() {
            assert!(
                start.elapsed() < Duration::from_secs(30),
                "{}",
                fs::read_to_string(&log).unwrap()
            );
            thread::sleep(Duration::from_millis(50));
        }
    };
    let dev = Dev(run("dev")
        .stderr(fs::File::create(&log).unwrap())
        .spawn()
        .unwrap());
    wait(&|| response(dir).starts_with("one "));
    let first = response(dir);
    assert!(check().status.success());
    let contract = out.join("contract.json");
    let base = dir.join("base.json");
    fs::copy(&contract, &base).unwrap();
    let stable = out.join("nested/stable.ts");
    let types = out.join("api_t.d.ts");
    let map = out.join("api_t.d.ts.map");
    let snapshot = || {
        [&stable, &types, &map, &out.join("api.ts")].map(|p| {
            (
                fs::read(p).unwrap(),
                p.metadata().unwrap().modified().unwrap(),
            )
        })
    };
    let good = snapshot();
    let dir_time = out.metadata().unwrap().modified().unwrap();
    edit(&format!("{SOURCE}\n// implementation only"));
    wait(&|| {
        let reply = response(dir);
        reply.starts_with("one ") && reply != first
    });
    assert_eq!(snapshot(), good);
    assert_eq!(out.metadata().unwrap().modified().unwrap(), dir_time);

    let running = response(dir);
    for (n, src) in ["bad rust".into(), SOURCE.replace("\"one\"", "\"bad-map\"")]
        .iter()
        .enumerate()
    {
        edit(src);
        wait(&|| {
            fs::read_to_string(&log)
                .unwrap()
                .matches("generator failed")
                .count()
                > n
        });
        assert_eq!(response(dir), running);
        assert_eq!(snapshot(), good);
    }
    let errors = fs::read_to_string(&log).unwrap();
    assert!(errors.contains("failed at source map"), "{errors}");

    // Fail spawn after the new directory has been published.
    fs::remove_file(&server).unwrap();
    fs::write(&server, "not executable").unwrap();
    edit(&SOURCE.replace("\"one\"", "\"unstartable\""));
    wait(&|| {
        fs::read_to_string(&log)
            .unwrap()
            .contains("starting new server")
    });
    wait(&|| response(dir).starts_with("one "));
    assert_eq!(snapshot(), good);
    fs::remove_file(&server).unwrap();
    symlink(&binary, &server).unwrap();

    let stale = out.join("nested/obsolete.ts");
    fs::write(&stale, "stale").unwrap();
    fs::write(&types, "edited").unwrap();
    fs::remove_file(&map).unwrap();
    edit(&SOURCE.replace("\"one\"", "\"two\""));
    wait(&|| response(dir).starts_with("two "));
    assert_eq!(snapshot()[0], good[0]);
    assert!(fs::read_to_string(&types).unwrap().contains("two:"));
    assert!(!stale.exists() && check().status.success());
    let diff = Command::new(CLI)
        .current_dir(dir)
        .args(["rspc", "diff", "base.json", "--format", "json", "--"])
        .arg(&binary)
        .arg("generate")
        .output()
        .unwrap();
    assert!(
        diff.status.success(),
        "{}",
        String::from_utf8_lossy(&diff.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&diff.stdout).unwrap();
    assert_eq!(
        report["summary"],
        serde_json::json!({"breaking":1,"warning":0,"safe":1})
    );
    assert_ne!(fs::read(&base).unwrap(), fs::read(&contract).unwrap());
    drop(dev);
    assert!(response(dir).is_empty());

    fs::write(&stale, "stale").unwrap();
    fs::write(&types, "edited").unwrap();
    fs::remove_file(&map).unwrap();
    let drift = check();
    assert!(!drift.status.success());
    let errors = String::from_utf8_lossy(&drift.stderr);
    for message in [
        "stale out/nested/obsolete.ts",
        "changed out/api_t.d.ts",
        "missing out/api_t.d.ts.map",
    ] {
        assert!(errors.contains(message), "{errors}");
    }
    assert!(stale.exists() && !map.exists());
    assert_eq!(fs::read_to_string(&types).unwrap(), "edited");
}
