use super::ProcessTree;
use rustix::{
    io::Errno,
    process::{Pid, Signal, WaitId, WaitIdOptions, waitid},
};
use std::{
    cell::Cell,
    os::unix::process::ExitStatusExt,
    process::{Child, Command, Stdio},
};

thread_local! {
    static OBSERVATION_ERROR: Cell<Option<Errno>> = const { Cell::new(None) };
}

impl ProcessTree {
    pub(super) fn take_observation_error() -> Option<Errno> {
        OBSERVATION_ERROR.take()
    }
}

fn child_waiting_for_input() -> (Child, ProcessTree) {
    let mut command = Command::new("cat");
    command.stdin(Stdio::piped()).stdout(Stdio::null());
    ProcessTree::configure(&mut command);
    let child = command.spawn().unwrap();
    let tree = ProcessTree::attach(&child).unwrap();
    (child, tree)
}

#[test]
fn observation_echild_disables_process_tree_signals() {
    let (mut child, tree) = child_waiting_for_input();
    OBSERVATION_ERROR.set(Some(Errno::CHILD));
    let error = tree.wait(&mut child).unwrap_err();
    let stopped = tree.is_stopped();
    tree.request_stop();
    tree.request_graceful_stop();
    drop(tree);
    assert!(child.wait().unwrap().success());
    assert!(stopped);
    assert_eq!(error.raw_os_error(), Some(Errno::CHILD.raw_os_error()));
}

#[test]
fn observation_failure_kills_and_reaps_the_child_before_returning_the_original_error() {
    let (mut child, tree) = child_waiting_for_input();
    let leader = Pid::from_child(&child);
    OBSERVATION_ERROR.set(Some(Errno::PERM));
    let error = tree.has_exited(&mut child).unwrap_err();
    #[expect(
        clippy::disallowed_methods,
        reason = "验证 ProcessTree 已回收指定的测试子进程"
    )]
    let observed = waitid(
        WaitId::Pid(leader),
        WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
    );
    let status = child.wait().unwrap();
    assert!(matches!(observed, Err(Errno::CHILD)));
    assert_eq!(status.signal(), Some(Signal::KILL.as_raw()));
    assert!(tree.is_stopped());
    assert_eq!(error.raw_os_error(), Some(Errno::PERM.raw_os_error()));
}
