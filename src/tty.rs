use std::io::{IsTerminal, stdin};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use nix::unistd::{Pid, getpgrp, tcgetpgrp, tcsetpgrp};
use signal_hook::consts::SIGTTOU;

#[derive(Debug, Clone, Copy)]
pub struct Terminal {
    own: Pid,
    child: Pid,
}

impl Terminal {
    #[must_use]
    pub fn claim(child: Pid) -> Option<Self> {
        let input = stdin();
        if !input.is_terminal() {
            return None;
        }
        let own = getpgrp();
        if tcgetpgrp(&input).ok()? != own {
            return None;
        }
        signal_hook::flag::register(SIGTTOU, Arc::new(AtomicBool::new(false))).ok()?;
        let term = Self { own, child };
        term.give_to_child();
        Some(term)
    }

    pub fn give_to_child(self) {
        let _ = tcsetpgrp(stdin(), self.child);
    }

    pub fn take_back(self) {
        let _ = tcsetpgrp(stdin(), self.own);
    }
}

pub struct TerminalGuard(pub Option<Terminal>);

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        if let Some(t) = self.0 {
            t.take_back();
        }
    }
}
