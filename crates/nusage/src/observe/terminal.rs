//! Lend a controlling terminal to the observed process group for interactive reads.

use nix::{
    errno::Errno,
    sys::signal::{SigSet, SigmaskHow, Signal},
    unistd::{Pid, getpgrp, tcgetpgrp, tcsetpgrp},
};
use process_wrap::tokio::ChildWrapper;
use std::io::{self, stdin};

pub(super) struct Foreground(Pid);

// A fast child can exit or leave our session during either syscall. In that
// case keep observing its actual wait status. Propagate unrelated errors.
fn group_available(result: io::Result<()>) -> io::Result<bool> {
    match result {
        Ok(()) => Ok(true),
        Err(e) => match e.raw_os_error().map(Errno::from_raw) {
            Some(Errno::EPERM | Errno::ESRCH) => Ok(false),
            _ => Err(e),
        },
    }
}

pub(super) fn give_to(child: &dyn ChildWrapper) -> io::Result<Option<Foreground>> {
    let observer = getpgrp();
    // A pipe, a separate terminal or a background invocation grants us no control.
    if tcgetpgrp(stdin()) != Ok(observer) {
        return Ok(None);
    }
    let Some(id) = child.id() else {
        return Ok(None);
    };
    let group = Pid::from_raw(id as i32);
    if !group_available(tcsetpgrp(stdin(), group).map_err(Into::into))? {
        return Ok(None);
    }
    let guard = Foreground(observer);
    // An early read can already have stopped this group with SIGTTIN.
    Ok(group_available(child.signal(Signal::SIGCONT as i32))?.then_some(guard))
}

impl Drop for Foreground {
    fn drop(&mut self) {
        // The child may have lent the terminal to a nested job and exited
        // before reclaiming it. Restore the group that made the handoff.
        // tcsetpgrp from the background normally stops the caller. Block
        // SIGTTOU only on this thread while returning the terminal.
        let mut block = SigSet::empty();
        block.add(Signal::SIGTTOU);
        if let Ok(previous) = block.thread_swap_mask(SigmaskHow::SIG_BLOCK) {
            let _ = tcsetpgrp(stdin(), self.0);
            let _ = previous.thread_set_mask();
        }
    }
}

#[test]
fn only_a_departed_group_can_skip_the_handoff() {
    for errno in [Errno::ESRCH, Errno::EPERM] {
        assert!(!group_available(Err(errno.into())).unwrap());
    }
    let error = group_available(Err(Errno::EIO.into())).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(Errno::EIO as i32));
}
