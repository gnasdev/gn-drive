//! The short rclone commands a client is running. Each may read `rclone.conf`
//! and write a refreshed token back, so none may outlive a lock.

use parking_lot::{Condvar, Mutex};
use std::time::{Duration, Instant};

#[derive(Default)]
struct State {
    closed: bool,
    reads: usize,
    writes: usize,
}

#[derive(Default)]
pub(super) struct Jobs {
    state: Mutex<State>,
    idle: Condvar,
}

/// One running command. A write changes the config or files on a remote, so it
/// is waited for; a read is stopped.
pub(crate) struct Job<'a> {
    jobs: &'a Jobs,
    write: bool,
}

impl Jobs {
    /// `None` once the client is closed and no change is in progress.
    pub(super) fn enter(&self, write: bool) -> Option<Job<'_>> {
        let mut st = self.state.lock();
        // A change already under way may need more commands to finish or undo.
        if st.closed && st.writes == 0 {
            return None;
        }
        if write {
            st.writes += 1;
        } else {
            st.reads += 1;
        }
        Some(Job { jobs: self, write })
    }

    /// Whether running reads are to be stopped.
    pub(super) fn closed(&self) -> bool {
        let st = self.state.lock();
        st.closed && st.writes == 0
    }

    pub(super) fn writing(&self) -> bool {
        self.state.lock().writes > 0
    }

    #[cfg(test)]
    pub(super) fn close_asked(&self) -> bool {
        self.state.lock().closed
    }

    /// Refuse new commands, which also stops the reads that are running.
    pub(super) fn stop(&self) {
        self.state.lock().closed = true;
    }

    /// [`Self::stop`], then wait until nothing runs, at most `limit`.
    pub(super) fn close(&self, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        let mut st = self.state.lock();
        st.closed = true;
        while st.reads + st.writes > 0 {
            if self.idle.wait_until(&mut st, deadline).timed_out() {
                return false;
            }
        }
        true
    }
}

impl Drop for Job<'_> {
    fn drop(&mut self) {
        let mut st = self.jobs.state.lock();
        if self.write {
            st.writes -= 1;
        } else {
            st.reads -= 1;
        }
        self.jobs.idle.notify_all();
    }
}
