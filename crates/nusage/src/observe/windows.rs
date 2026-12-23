//! What Windows leaves to the observer, where Unix has process groups and replaces the standard streams of a started program.

use std::{
    io,
    os::windows::io::{AsRawHandle as _, IntoRawHandle as _},
};

use filedescriptor::{FileDescriptor, StdioDescriptor};
use win32job::{ExtendedLimitInfo, Job};

/// A job that holds this process, and so all that it starts from then on.
/// When a supervisor terminates the observer, Windows closes the job and stops the rest of it.
pub(super) struct EndsWithObserver(Job);

impl EndsWithObserver {
    pub(super) fn new() -> io::Result<Self> {
        let job = Job::create_with_limit_info(ExtendedLimitInfo::new().limit_kill_on_job_close())
            .map_err(io::Error::other)?;
        job.assign_current_process().map_err(io::Error::other)?;
        Ok(Self(job))
    }
}

/// An observer that gets to its end leaves running what the script left running, as `nus` does.
impl Drop for EndsWithObserver {
    fn drop(&mut self) {
        // The job closes after this. With its limit still set, that would stop this process, too.
        let _ = self.0.set_extended_limit_info(&ExtendedLimitInfo::new());
    }
}

/// Keep the observer's own output to itself, by replacing it with a copy that no started program inherits.
/// Windows hands a program every inheritable handle, not only its standard ones.
/// One that the script left running would so hold the pipe of the events open, and who reads them would wait for it.
pub(super) fn keep_output() -> io::Result<()> {
    let output = FileDescriptor::redirect_stdio(&io::stdout(), StdioDescriptor::Stdout)
        .map_err(io::Error::other)?;
    let errors = FileDescriptor::redirect_stdio(&io::stderr(), StdioDescriptor::Stderr)
        .map_err(io::Error::other)?;
    // Both can be the same handle, which closes once.
    if errors.as_raw_handle() == output.as_raw_handle() {
        let _ = errors.into_raw_handle();
    }
    Ok(())
}
