//! What a command spends on the model, the budget a caller can put on it, and the cap on model
//! work in flight across every database a server holds.

use std::cell::{Cell, RefCell};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::config::LlmConfig;
use crate::llm::Usage;

/// Limits a caller can put on one command. When one is reached the command stops before its
/// next turn with the model, and its operation is rolled back.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Budget {
    /// Requests to the model, across everything the command does.
    pub max_turns: Option<u32>,
    pub max_output_tokens: Option<u64>,
    /// From when the command arrived, waiting for its turn included.
    pub deadline_ms: Option<u64>,
}

/// The JSON Schema of a budget, for the servers.
pub fn budget_schema() -> Value {
    json!({
        "type": "object",
        "description": "Limits on the model work. The command stops when one is reached, rolls \
                        back and says which (`budget_exceeded`).",
        "properties": {
            "max_turns": { "type": "integer", "minimum": 1 },
            "max_output_tokens": { "type": "integer", "minimum": 1 },
            "deadline_ms": { "type": "integer", "minimum": 0 }
        },
        "additionalProperties": false
    })
}

/// Why a command stopped before it finished.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    /// A limit of its budget, by name.
    Budget(&'static str),
    /// Too much model work was already waiting.
    Busy,
}

/// Adds up what one command spent on the model and holds it to its budget. The agent reports
/// to it before and after every request.
pub struct Meter {
    provider: RefCell<String>,
    model: RefCell<String>,
    usage: Cell<Usage>,
    turns: Cell<u32>,
    /// Time spent waiting on the model.
    took: Cell<Duration>,
    budget: Budget,
    started: Instant,
    gate: Option<Arc<Gate>>,
    /// Taken on the first request and kept until the command ends.
    slot: RefCell<Option<Slot>>,
    stopped: Cell<Option<Stop>>,
}

impl Default for Meter {
    fn default() -> Meter {
        Meter::new(Budget::default(), None)
    }
}

impl Meter {
    pub fn new(budget: Budget, gate: Option<Arc<Gate>>) -> Meter {
        Meter {
            provider: RefCell::default(),
            model: RefCell::default(),
            usage: Cell::default(),
            turns: Cell::new(0),
            took: Cell::default(),
            budget,
            started: Instant::now(),
            gate,
            slot: RefCell::new(None),
            stopped: Cell::new(None),
        }
    }

    /// Which model the usage is for.
    pub fn name(&self, llm: &LlmConfig) {
        self.name_as(llm.provider.key(), &llm.model);
    }

    /// The provider and model the usage is for (empty until a model is connected).
    pub fn names(&self) -> (String, String) {
        (self.provider.borrow().clone(), self.model.borrow().clone())
    }

    pub fn name_as(&self, provider: &str, model: &str) {
        *self.provider.borrow_mut() = provider.to_string();
        *self.model.borrow_mut() = model.to_string();
    }

    /// Whether another request to the model is allowed; the first one also waits for a slot.
    pub fn before_turn(&self) -> Result<()> {
        let b = self.budget;
        if let Some(max) = b.max_turns
            && self.turns.get() >= max
        {
            return self.stop("max_turns", format!("{max} turns"));
        }
        if let Some(max) = b.max_output_tokens
            && self.usage.get().output_tokens >= max
        {
            return self.stop("max_output_tokens", format!("{max} output tokens"));
        }
        let until = self.deadline();
        if until.is_some_and(|u| Instant::now() >= u) {
            return self.stop("deadline_ms", format!("{} ms", b.deadline_ms.unwrap_or(0)));
        }
        if let Some(gate) = &self.gate
            && self.slot.borrow().is_none()
        {
            match gate.enter(until) {
                Ok(slot) => *self.slot.borrow_mut() = Some(slot),
                Err(Stop::Busy) => {
                    self.stopped.set(Some(Stop::Busy));
                    bail!("the server has too much model work waiting; try again shortly");
                }
                Err(Stop::Budget(limit)) => {
                    return self.stop(limit, "while waiting for the model".into());
                }
            }
        }
        self.turns.set(self.turns.get() + 1);
        Ok(())
    }

    /// What one request to the model cost (None if it failed) and how long it took.
    pub fn after_turn(&self, usage: Option<Usage>, took: Duration) {
        self.took.set(self.took.get() + took);
        if let Some(u) = usage {
            let mut total = self.usage.get();
            total += u;
            self.usage.set(total);
        }
        if let Some(gate) = &self.gate {
            gate.note(usage.is_some());
        }
    }

    fn deadline(&self) -> Option<Instant> {
        self.budget
            .deadline_ms
            .map(|ms| self.started + Duration::from_millis(ms))
    }

    fn stop(&self, limit: &'static str, what: String) -> Result<()> {
        self.stopped.set(Some(Stop::Budget(limit)));
        bail!("stopped by the budget: {limit} reached ({what}); the operation was rolled back")
    }

    pub fn stopped(&self) -> Option<Stop> {
        self.stopped.get()
    }

    /// The `usage` object of an answer, if the model was asked anything.
    pub fn report(&self) -> Option<Value> {
        if self.turns.get() == 0 {
            return None;
        }
        let u = self.usage.get();
        Some(json!({
            "provider": *self.provider.borrow(),
            "model": *self.model.borrow(),
            "input_tokens": u.input_tokens,
            "cached_input_tokens": u.cached_input_tokens,
            "cache_write_input_tokens": u.cache_write_input_tokens,
            "output_tokens": u.output_tokens,
            "turns": self.turns.get(),
            "ms": self.took.get().as_millis() as u64,
        }))
    }
}

/// The cap on model work in flight across all databases: so many commands talk to the model
/// at once, so many more wait, and the rest are turned away.
pub struct Gate {
    slots: usize,
    queue: usize,
    state: Mutex<GateState>,
    freed: Condvar,
}

#[derive(Default)]
struct GateState {
    busy: usize,
    waiting: usize,
    last_ok: Option<Instant>,
    last_error: Option<Instant>,
}

/// One command's place among those talking to the model; given back when dropped.
pub struct Slot(Arc<Gate>);

impl Drop for Slot {
    fn drop(&mut self) {
        let mut s = self.0.lock();
        s.busy -= 1;
        self.0.freed.notify_one();
    }
}

impl Gate {
    pub fn new(slots: usize, queue: usize) -> Arc<Gate> {
        Arc::new(Gate {
            slots: slots.max(1),
            queue,
            state: Mutex::default(),
            freed: Condvar::new(),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, GateState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Waits for a slot until `until`. Busy if the queue is already full.
    fn enter(self: &Arc<Self>, until: Option<Instant>) -> std::result::Result<Slot, Stop> {
        let mut s = self.lock();
        if s.busy < self.slots {
            s.busy += 1;
            return Ok(Slot(self.clone()));
        }
        if s.waiting >= self.queue {
            return Err(Stop::Busy);
        }
        s.waiting += 1;
        loop {
            let left = until.map(|u| u.saturating_duration_since(Instant::now()));
            if left == Some(Duration::ZERO) {
                s.waiting -= 1;
                return Err(Stop::Budget("deadline_ms"));
            }
            s = match left {
                Some(left) => {
                    self.freed
                        .wait_timeout(s, left)
                        .unwrap_or_else(|e| e.into_inner())
                        .0
                }
                None => self.freed.wait(s).unwrap_or_else(|e| e.into_inner()),
            };
            if s.busy < self.slots {
                s.waiting -= 1;
                s.busy += 1;
                return Ok(Slot(self.clone()));
            }
        }
    }

    fn note(&self, ok: bool) {
        let mut s = self.lock();
        match ok {
            true => s.last_ok = Some(Instant::now()),
            false => s.last_error = Some(Instant::now()),
        }
    }

    /// How many commands may hold or wait for a slot at once.
    pub fn capacity(&self) -> usize {
        self.slots + self.queue
    }

    /// For `GET /health`.
    pub fn health(&self) -> Value {
        let s = self.lock();
        let ago = |t: Option<Instant>| t.map(|t| t.elapsed().as_secs());
        json!({
            "slots": self.slots,
            "queue": self.queue,
            "in_flight": s.busy,
            "waiting": s.waiting,
            "last_ok_secs_ago": ago(s.last_ok),
            "last_error_secs_ago": ago(s.last_error),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn turn(m: &Meter, output: u64) -> Result<()> {
        m.before_turn()?;
        m.after_turn(
            Some(Usage {
                input_tokens: 10,
                cached_input_tokens: 5,
                cache_write_input_tokens: 0,
                output_tokens: output,
            }),
            Duration::from_millis(2),
        );
        Ok(())
    }

    #[test]
    fn a_budget_stops_at_the_first_limit_and_says_which() {
        let m = Meter::default();
        assert_eq!(m.report(), None, "no model, no usage");
        let m = Meter::new(
            Budget {
                max_turns: Some(2),
                ..Budget::default()
            },
            None,
        );
        m.name_as("anthropic", "claude-x");
        turn(&m, 1).unwrap();
        turn(&m, 1).unwrap();
        let e = turn(&m, 1).unwrap_err().to_string();
        assert!(e.contains("max_turns"), "{e}");
        assert_eq!(m.stopped(), Some(Stop::Budget("max_turns")));
        let r = m.report().unwrap();
        assert_eq!(r["turns"], 2);
        assert_eq!(r["input_tokens"], 20);
        assert_eq!(r["cached_input_tokens"], 10);
        assert_eq!(r["output_tokens"], 2);
        assert_eq!(r["provider"], "anthropic");

        let m = Meter::new(
            Budget {
                max_output_tokens: Some(15),
                ..Budget::default()
            },
            None,
        );
        turn(&m, 10).unwrap();
        turn(&m, 10).unwrap();
        assert!(turn(&m, 10).is_err());
        assert_eq!(m.stopped(), Some(Stop::Budget("max_output_tokens")));

        let m = Meter::new(
            Budget {
                deadline_ms: Some(0),
                ..Budget::default()
            },
            None,
        );
        assert!(turn(&m, 1).is_err());
        assert_eq!(m.stopped(), Some(Stop::Budget("deadline_ms")));
        assert_eq!(m.report(), None);
    }

    #[test]
    fn the_gate_lets_so_many_in_queues_some_and_turns_the_rest_away() {
        let gate = Gate::new(1, 1);
        let first = Meter::new(Budget::default(), Some(gate.clone()));
        first.before_turn().unwrap();
        assert_eq!(gate.health()["in_flight"], 1);

        // The second waits; while it does, a third is turned away.
        let g = gate.clone();
        let waiting = std::thread::spawn(move || {
            let m = Meter::new(Budget::default(), Some(g));
            m.before_turn().is_ok()
        });
        while gate.health()["waiting"] != 1 {
            std::thread::yield_now();
        }
        let third = Meter::new(Budget::default(), Some(gate.clone()));
        assert!(third.before_turn().is_err());
        assert_eq!(third.stopped(), Some(Stop::Busy));

        // A deadline also ends a wait.
        let gate2 = Gate::new(1, 5);
        let holder = Meter::new(Budget::default(), Some(gate2.clone()));
        holder.before_turn().unwrap();
        let late = Meter::new(
            Budget {
                deadline_ms: Some(30),
                ..Budget::default()
            },
            Some(gate2.clone()),
        );
        assert!(late.before_turn().is_err());
        assert_eq!(late.stopped(), Some(Stop::Budget("deadline_ms")));
        assert_eq!(gate2.health()["waiting"], 0);

        // When the first command ends its slot goes to the one waiting.
        drop(first);
        assert!(waiting.join().unwrap());
        assert_eq!(gate.health()["in_flight"], 0);
    }
}
