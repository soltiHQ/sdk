//! One transaction binds every recorded invocation to its next response.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, MutexGuard},
};

pub(super) struct Script<C, R>(Arc<Mutex<State<C, R>>>);

struct State<C, R> {
    calls: Vec<C>,
    replies: VecDeque<R>,
    extra: usize,
}

impl<C, R> Clone for Script<C, R> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<C, R> Script<C, R> {
    pub(super) fn new(replies: impl IntoIterator<Item = R>) -> Self {
        Self(Arc::new(Mutex::new(State {
            calls: Vec::new(),
            replies: replies.into_iter().collect(),
            extra: 0,
        })))
    }

    fn lock(&self) -> MutexGuard<'_, State<C, R>> {
        self.0.lock().unwrap_or_else(|error| error.into_inner())
    }

    pub(super) fn next(&self, call: C) -> R {
        let mut state = self.lock();
        state.calls.push(call);
        if let Some(reply) = state.replies.pop_front() {
            return reply;
        }
        state.extra += 1;
        drop(state);
        panic!("unexpected mock call after the last scripted response");
    }

    pub(super) fn take(&self) -> Vec<C> {
        std::mem::take(&mut self.lock().calls)
    }

    pub(super) fn remaining(&self) -> usize {
        self.lock().replies.len()
    }

    #[track_caller]
    pub(super) fn assert_done(&self) {
        let (remaining, extra) = {
            let state = self.lock();
            (state.replies.len(), state.extra)
        };
        assert_eq!(extra, 0, "unexpected mock calls");
        assert_eq!(remaining, 0, "unused mock responses");
    }
}
