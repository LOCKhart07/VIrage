// SPDX-License-Identifier: GPL-3.0-or-later
//! Optional, read-only diagnostics for unattended runs (#178). Record the
//! first observation of each active thread, never addresses or game strings.

use std::collections::BTreeSet;

use crate::startup::{ScriptThreads, ThreadScan, boot_script};
use crate::title::startup::{MAX_THREADS, STATE_ENDED};

#[derive(Default)]
pub(crate) struct Trace {
    visible: bool,
    seen: BTreeSet<(u32, u32)>,
    incomplete: bool,
}

impl Trace {
    pub(crate) fn observe(
        &mut self,
        world: &impl ScriptThreads,
        tick: u64,
        run: Option<u64>,
        mut emit: impl FnMut(&str),
    ) {
        if !self.visible {
            if !world.player_present() || world.screen_faded_out() {
                return;
            }
            self.visible = true;
            emit(&format!("script trace tick={tick} live baseline"));
        }
        let (threads, partial) = match world.threads() {
            ThreadScan::Complete(t) => (t, false),
            ThreadScan::Partial(t) => (t, true),
            ThreadScan::Unavailable => (Vec::new(), true),
        };
        if partial != self.incomplete {
            self.incomplete = partial;
            let state = if partial {
                "incomplete scan, starts may be missed"
            } else {
                "complete scan resumed"
            };
            emit(&format!("script trace tick={tick} {state}"));
        }
        let mut current = BTreeSet::new();
        for t in threads {
            if t.id == 0 || t.state >= STATE_ENDED {
                continue;
            }
            let key = (t.id, t.name_hash);
            if current.insert(key) && !self.seen.contains(&key) {
                let name = boot_script(t.name_hash).unwrap_or("unknown");
                let phase = run.map_or_else(|| "outside".to_owned(), |id| id.to_string());
                emit(&format!(
                    "script trace tick={tick} run={phase} thread={} hash=0x{:08X} name={name}",
                    t.id, t.name_hash
                ));
            }
        }
        // Missing slots are not evidence of termination. Bound history even
        // if every subsequent scan is incomplete and IDs keep changing.
        if partial && current.len() + self.seen.len() <= 2 * usize::from(MAX_THREADS) {
            current.append(&mut self.seen);
        }
        self.seen = current;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::startup::tests::{FakeScripts, thread};
    use crate::title::startup::STORY000;

    #[test]
    fn trace_logs_the_live_baseline_new_threads_and_restarts_without_mutating_the_world() {
        let w = FakeScripts::new(vec![
            thread(0x1234, 1, 0, STORY000),
            thread(0x5678, 0, 0, 123),
            thread(0x9876, 2, STATE_ENDED, 456),
        ]);
        let mut trace = Trace::default();
        let mut lines = Vec::new();
        w.faded.set(true);
        trace.observe(&w, 1, None, |s| lines.push(s.to_owned()));
        assert!(lines.is_empty());
        w.faded.set(false);
        trace.observe(&w, 2, None, |s| lines.push(s.to_owned()));
        assert_eq!(lines.len(), 2);
        assert!(
            lines[1].contains("tick=2 run=outside thread=1") && lines[1].contains("name=story000")
        );
        assert!(!lines[1].contains("1234"));
        w.threads.borrow_mut().push(thread(0x7777, 42, 0, 0xab));
        trace.observe(&w, 3, Some(7), |s| lines.push(s.to_owned()));
        assert!(lines[2].contains("tick=3 run=7 thread=42 hash=0x000000AB"));
        w.unreadable.set(true);
        trace.observe(&w, 4, Some(7), |s| lines.push(s.to_owned()));
        w.unreadable.set(false);
        w.partial.set(true);
        trace.observe(&w, 5, Some(7), |s| lines.push(s.to_owned()));
        w.partial.set(false);
        trace.observe(&w, 6, Some(7), |s| lines.push(s.to_owned()));
        assert_eq!(lines.len(), 5);
        assert!(lines[3].contains("incomplete") && lines[4].contains("resumed"));
        w.threads.borrow_mut()[3].state = STATE_ENDED;
        trace.observe(&w, 7, Some(7), |s| lines.push(s.to_owned()));
        w.threads.borrow_mut()[3].state = 0;
        trace.observe(&w, 8, Some(7), |s| lines.push(s.to_owned()));
        assert_eq!(lines.len(), 6);
        assert!(lines[5].contains("tick=8 run=7 thread=42"));
        assert!(w.kills.borrow().is_empty());
        assert_eq!(w.cams_off.get(), 0);
    }
}
