//! Lend a controlling terminal to the observed process group for interactive reads.

use nix::{
    sys::signal::{SigSet, SigmaskHow, Signal},
    unistd::{Pid, getpgrp, tcgetpgrp, tcsetpgrp},
};
use process_wrap::tokio::ChildWrapper;
use std::io::{self, stdin};

pub(super) struct Foreground {
    observer: Pid,
    child: Pid,
}

pub(super) fn give_to(child: &dyn ChildWrapper) -> io::Result<Option<Foreground>> {
    let observer = getpgrp();
    // A pipe, a separate terminal or a background invocation grants us no control.
    if tcgetpgrp(stdin()) != Ok(observer) {
        return Ok(None);
    }
    let group = Pid::from_raw(child.id().expect("newly spawned child") as i32);
    tcsetpgrp(stdin(), group)?;
    let guard = Foreground {
        observer,
        child: group,
    };
    // An early read can already have stopped this group with SIGTTIN.
    child.signal(Signal::SIGCONT as i32)?;
    Ok(Some(guard))
}

impl Drop for Foreground {
    fn drop(&mut self) {
        if tcgetpgrp(stdin()) != Ok(self.child) {
            return;
        }
        // tcsetpgrp from the background normally stops the caller. Block
        // SIGTTOU only on this thread while returning the terminal.
        let mut block = SigSet::empty();
        block.add(Signal::SIGTTOU);
        if let Ok(previous) = block.thread_swap_mask(SigmaskHow::SIG_BLOCK) {
            let _ = tcsetpgrp(stdin(), self.observer);
            let _ = previous.thread_set_mask();
        }
    }
}
