#![cfg(unix)]

use emp_codex::quota::{QuotaControl, run_quota_query_persisting};
use emp_test_support::{Deadline, Observation, test_timeout};
use serde_json::json;
use std::fs;
use std::os::unix::net::UnixDatagram;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const LAUNCHER: &str = r#"#!/usr/bin/env python3
import json, os, pathlib, socket, subprocess, sys, time
root = pathlib.Path(__file__).parent
mode = (root / 'mode').read_text()
child = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(5)'],
    stdin=subprocess.DEVNULL, start_new_session=(mode == 'detached'))
(root / 'child').write_text(str(child.pid))
for line in sys.stdin:
    request = json.loads(line)
    if request.get('id') is None:
        continue
    if request['id'] == 2:
        auth = pathlib.Path(os.environ['CODEX_HOME']) / 'auth.json'
        value = json.loads(auth.read_text())
        value['tokens']['access_token'] = 'rotated-fixture'
        auth.write_text(json.dumps(value))
        if mode in ('cancel', 'deadline'):
            with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as ready:
                ready.sendto(b'1', str(root / 'ready'))
            sys.stdin.read()
            sys.exit(0)
        if mode != 'success':
            time.sleep(5)
    result = {'rateLimits': {'limitId':'codex', 'primary':{'usedPercent':7}}} if request['id'] == 3 else {}
    print(json.dumps({'id':request['id'], 'result':result}), flush=True)
"#;

fn check_launcher(mode: &str, cancel: bool) {
    let root = emp_test_support::fixture_dir().unwrap();
    let launcher = root.path().join("codex");
    emp_test_support::write_executable(&launcher, LAUNCHER);
    fs::write(root.path().join("mode"), mode).unwrap();
    let cancelled = Arc::new(AtomicBool::new(false));
    let budget = Duration::from_millis(500);
    let completion_bound = Duration::from_secs(3);
    let ready = (cancel || mode == "deadline").then(|| {
        let socket = UnixDatagram::bind(root.path().join("ready")).unwrap();
        let flag = Arc::clone(&cancelled);
        Observation::spawn(move |probe| {
            probe.observe(|deadline| {
                deadline.recv_datagram(&socket, &mut [0])?;
                if cancel {
                    flag.store(true, Ordering::Release);
                }
                Ok::<_, std::io::Error>(Instant::now())
            });
        })
    });
    let started = Instant::now();
    let deadline = (mode == "deadline").then(|| started + completion_bound - budget);
    let observed = ready.as_ref().map(|ready| {
        ready.begin(
            Deadline::starting_at(started, test_timeout(completion_bound)),
            "helper withheld account/read reply",
        )
    });
    let mut saved = None;
    let result = run_quota_query_persisting(
        &json!({"tokens":{"access_token":"fixture", "account_id":"fixture"}}),
        launcher.to_str().unwrap(),
        QuotaControl {
            timeout: if cancel || mode == "success" || mode == "deadline" {
                Duration::from_secs(4)
            } else {
                budget
            },
            deadline,
            cancelled: cancel.then_some(cancelled.as_ref()),
            account_cancelled: None,
            start_cancelled: None,
        },
        true,
        |auth| {
            saved = Some(auth.clone());
            Ok(())
        },
    );
    let finished = Instant::now();
    if let Some(observed) = observed {
        let ready = observed.wait().unwrap().expect("read helper readiness");
        if let Some(deadline) = deadline {
            assert!(
                ready <= deadline - budget,
                "helper startup used the reply budget"
            );
            assert!(
                finished >= deadline,
                "helper returned before the absolute deadline"
            );
        }
    }
    let elapsed = finished.duration_since(started);
    // Always clean up the deliberately detached fixture before assertions.
    let pid: i32 = fs::read_to_string(root.path().join("child"))
        .unwrap()
        .parse()
        .unwrap();
    // SAFETY: kill with signal zero only probes the fixture PID and takes no pointers.
    let running = unsafe { libc::kill(pid, 0) } == 0;
    #[cfg(target_os = "linux")]
    let running = running
        && fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
            !stat
                .rsplit_once(')')
                .unwrap()
                .1
                .trim_start()
                .starts_with('Z')
        });
    // SAFETY: the PID belongs to the disposable fixture child; kill takes no pointers.
    unsafe { libc::kill(pid, libc::SIGKILL) };

    if mode == "success" {
        assert!(result.is_ok(), "{result:?}");
    } else {
        assert_eq!(
            result.unwrap_err().code(),
            if cancel {
                "quota_cancelled"
            } else {
                "quota_timeout"
            }
        );
    }
    assert!(
        elapsed < completion_bound,
        "helper retained the pipes for {elapsed:?}"
    );
    assert_eq!(saved.unwrap()["tokens"]["access_token"], "rotated-fixture");
    #[cfg(target_os = "linux")]
    if mode != "detached" {
        assert!(!running, "the launcher child survived quota cleanup");
    }
    #[cfg(not(target_os = "linux"))]
    let _ = running;
}

#[test]
fn timeout_stops_the_launcher_tree_and_preserves_rotated_credentials() {
    check_launcher("timeout", false);
}

#[test]
fn an_absolute_deadline_bounds_the_reply_wait_after_the_helper_starts() {
    check_launcher("deadline", false);
}

#[test]
fn cancellation_stops_the_launcher_tree_and_preserves_rotated_credentials() {
    check_launcher("cancel", true);
}

#[test]
fn successful_launcher_exit_also_cleans_up_inherited_pipes() {
    check_launcher("success", false);
}

#[test]
fn detached_pipe_holder_cannot_block_reader_cleanup() {
    check_launcher("detached", false);
}
