//! What a command spends on the model, the budget a caller can put on it, and the cap on model
//! work in flight across every database a server holds.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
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
    /// Its app (folder) already holds as many slots and waiting places as one app may.
    AppBusy,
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
    /// Whose slot it is: the app's folder, so one app can't take every slot.
    app: String,
    /// Taken on the first request and kept until the command ends, or until its deadline,
    /// after which the gate no longer counts it (`Gate`).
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
            app: String::new(),
            slot: RefCell::new(None),
            stopped: Cell::new(None),
        }
    }

    /// The app (folder) whose slot this is.
    pub fn for_app(mut self, app: &str) -> Meter {
        self.app = app.to_string();
        self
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
            match gate.enter(&self.app, until) {
                Ok(slot) => *self.slot.borrow_mut() = Some(slot),
                Err(Stop::Busy) => {
                    self.stopped.set(Some(Stop::Busy));
                    bail!("the server has too much model work waiting; try again shortly");
                }
                Err(Stop::AppBusy) => {
                    self.stopped.set(Some(Stop::AppBusy));
                    bail!(
                        "this app already has as much model work running and waiting as one app \
                         may; try again shortly"
                    );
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

    /// When the command must have ended, if its budget says: everything it runs (the model's
    /// requests, each SQL statement) is stopped then.
    pub fn deadline(&self) -> Option<Instant> {
        self.budget
            .deadline_ms
            .map(|ms| self.started + Duration::from_millis(ms))
    }

    /// A request to the model that failed once the command's deadline had passed: the budget's
    /// `deadline_ms` stopped it (answered 422 with `budget_exceeded`, as a stop before a turn is),
    /// not the model.
    pub fn past_deadline(&self) -> Result<()> {
        match self.deadline() {
            Some(at) if Instant::now() >= at => {
                self.stop("deadline_ms", format!("{} ms", self.budget.deadline_ms.unwrap_or(0)))
            }
            _ => Ok(()),
        }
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
/// at once, so many more wait, and the rest are turned away. One app (folder) may hold at most
/// `app_slots` of the slots and `app_queue` of the waiting places at once, so one tenant can
/// never take them all. A slot held past its command's deadline stops counting then, whatever
/// the command is still doing.
pub struct Gate {
    slots: usize,
    queue: usize,
    app_slots: usize,
    app_queue: usize,
    state: Mutex<GateState>,
    freed: Condvar,
}

#[derive(Default)]
struct GateState {
    /// The slots taken: by id, whose and until when.
    held: HashMap<u64, (String, Option<Instant>)>,
    next: u64,
    /// Waiting, by app.
    waiting: HashMap<String, usize>,
    last_ok: Option<Instant>,
    last_error: Option<Instant>,
}

impl GateState {
    /// Forgets slots whose deadline has passed.
    fn expire(&mut self, now: Instant) {
        self.held
            .retain(|_, (_, until)| until.is_none_or(|u| now < u));
    }

    fn busy(&self) -> usize {
        self.held.len()
    }

    fn busy_for(&self, app: &str) -> usize {
        self.held.values().filter(|(a, _)| a == app).count()
    }

    fn waiting(&self) -> usize {
        self.waiting.values().sum()
    }

    fn waiting_for(&self, app: &str) -> usize {
        self.waiting.get(app).copied().unwrap_or(0)
    }

    fn unwait(&mut self, app: &str) {
        if let Some(n) = self.waiting.get_mut(app) {
            *n -= 1;
            if *n == 0 {
                self.waiting.remove(app);
            }
        }
    }

    /// The soonest a held slot runs out.
    fn next_expiry(&self) -> Option<Instant> {
        self.held.values().filter_map(|(_, u)| *u).min()
    }
}

/// One command's place among those talking to the model; given back when dropped.
pub struct Slot(Arc<Gate>, u64);

impl Drop for Slot {
    fn drop(&mut self) {
        let mut s = self.0.lock();
        s.held.remove(&self.1);
        self.0.freed.notify_all();
    }
}

impl Gate {
    /// No cap per app beyond the server's own.
    #[cfg(test)]
    pub fn new(slots: usize, queue: usize) -> Arc<Gate> {
        Gate::per_app(slots, queue, slots, queue)
    }

    /// With a cap per app: at most `app_slots` slots and `app_queue` waiting places each.
    pub fn per_app(slots: usize, queue: usize, app_slots: usize, app_queue: usize) -> Arc<Gate> {
        let slots = slots.max(1);
        Arc::new(Gate {
            slots,
            queue,
            app_slots: app_slots.clamp(1, slots),
            app_queue: app_queue.min(queue),
            state: Mutex::default(),
            freed: Condvar::new(),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, GateState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn take(self: &Arc<Self>, s: &mut GateState, app: &str, until: Option<Instant>) -> Slot {
        s.next += 1;
        let id = s.next;
        s.held.insert(id, (app.to_string(), until));
        Slot(self.clone(), id)
    }

    /// Waits for a slot for `app` until `until`. Busy if the queue is already full; AppBusy if
    /// the app already holds or waits for as many as one app may. The slot is held until it is
    /// dropped or `until` passes.
    fn enter(
        self: &Arc<Self>,
        app: &str,
        until: Option<Instant>,
    ) -> std::result::Result<Slot, Stop> {
        let mut s = self.lock();
        s.expire(Instant::now());
        let free = |s: &GateState| s.busy() < self.slots && s.busy_for(app) < self.app_slots;
        if free(&s) {
            return Ok(self.take(&mut s, app, until));
        }
        if s.waiting() >= self.queue {
            return Err(Stop::Busy);
        }
        if s.waiting_for(app) >= self.app_queue {
            return Err(Stop::AppBusy);
        }
        *s.waiting.entry(app.to_string()).or_default() += 1;
        loop {
            let now = Instant::now();
            let left = until.map(|u| u.saturating_duration_since(now));
            if left == Some(Duration::ZERO) {
                s.unwait(app);
                return Err(Stop::Budget("deadline_ms"));
            }
            // Woken when a slot is given back, or when one runs out.
            let expiry = s.next_expiry().map(|e| e.saturating_duration_since(now));
            let wait = match (left, expiry) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
            s = match wait {
                Some(w) => {
                    self.freed
                        .wait_timeout(s, w.max(Duration::from_millis(1)))
                        .unwrap_or_else(|e| e.into_inner())
                        .0
                }
                None => self.freed.wait(s).unwrap_or_else(|e| e.into_inner()),
            };
            s.expire(Instant::now());
            if free(&s) {
                s.unwait(app);
                return Ok(self.take(&mut s, app, until));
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

    /// How many commands of one app may hold or wait for a slot at once.
    pub fn app_capacity(&self) -> usize {
        self.app_slots + self.app_queue
    }

    /// The cap per app: slots and waiting places.
    pub fn per_app_caps(&self) -> (usize, usize) {
        (self.app_slots, self.app_queue)
    }

    /// For `GET /health`.
    pub fn health(&self) -> Value {
        let mut s = self.lock();
        s.expire(Instant::now());
        let ago = |t: Option<Instant>| t.map(|t| t.elapsed().as_secs());
        json!({
            "slots": self.slots,
            "queue": self.queue,
            "slots_per_app": self.app_slots,
            "queue_per_app": self.app_queue,
            "in_flight": s.busy(),
            "waiting": s.waiting(),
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

    #[test]
    fn one_app_holds_at_most_its_share_and_a_slot_runs_out_at_its_deadline() {
        let gate = Gate::per_app(4, 4, 1, 1);
        let a = Meter::new(Budget::default(), Some(gate.clone())).for_app("alpha");
        a.before_turn().unwrap();
        // alpha's second waits (its one waiting place); its third is turned away with AppBusy.
        let g = gate.clone();
        let waiting = std::thread::spawn(move || {
            let m = Meter::new(
                Budget {
                    deadline_ms: Some(300),
                    ..Budget::default()
                },
                Some(g),
            )
            .for_app("alpha");
            m.before_turn().map_err(|_| m.stopped())
        });
        while gate.health()["waiting"] != 1 {
            std::thread::yield_now();
        }
        let third = Meter::new(Budget::default(), Some(gate.clone())).for_app("alpha");
        assert!(third.before_turn().is_err());
        assert_eq!(third.stopped(), Some(Stop::AppBusy));
        // Another app still gets a slot at once.
        let b = Meter::new(Budget::default(), Some(gate.clone())).for_app("beta");
        b.before_turn().unwrap();
        assert_eq!(gate.health()["in_flight"], 2);
        // alpha's waiting one gives up at its deadline, its slot still taken.
        assert_eq!(
            waiting.join().unwrap().unwrap_err(),
            Some(Stop::Budget("deadline_ms"))
        );

        // A slot whose command is past its deadline no longer counts, whatever it is doing.
        let one = Gate::new(1, 1);
        let stuck = Meter::new(
            Budget {
                deadline_ms: Some(50),
                ..Budget::default()
            },
            Some(one.clone()),
        );
        stuck.before_turn().unwrap();
        let started = Instant::now();
        let next = Meter::new(Budget::default(), Some(one.clone()));
        next.before_turn().unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(one.health()["in_flight"], 1);
        drop(stuck);
        assert_eq!(one.health()["in_flight"], 1);
    }
}
