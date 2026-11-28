//! The live settings: each module updates only its own fields of the full config, and
//! changes are saved after a debounce.
use crate::{
    settings::{self, DefaultReason, Policy, SaveError, Saved, Selection, Slot, Status},
    settings_boot::Snapshot,
    settings_flash::{self, Fault, Io, RuntimeFlash},
};
use core::fmt::{self, Write};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Failure {
    Argument,
    Busy,
    Protected,
    Generation,
    RescanRequired,
    Flash,
}
impl Failure {
    pub(crate) fn reason(self) -> &'static str {
        match self {
            Self::Argument => "arg",
            Self::Busy => "busy",
            Self::Protected => "protected",
            Self::Generation => "generation",
            Self::RescanRequired => "rescan-required",
            Self::Flash => "flash",
        }
    }
}
fn backend(error: settings_flash::Error) -> Failure {
    // A poisoned error never returns through RuntimeFlash (it halts). Busy does not mean
    // the Store's state is confirmed: the scan may already have marked ReadError.
    match error.first {
        Fault::Busy | Fault::Transport => Failure::Busy,
        Fault::Protected => Failure::Protected,
        _ => Failure::Flash,
    }
}
// A change is saved 2 s after the last one, at most 10 s after the first; a failed save
// is retried after 3 s, 3 attempts in all.
#[derive(Default)]
struct Autosave {
    pending: bool,
    first: u32,
    changed: u32,
    tried: u32,
    tries: u8,
}
impl Autosave {
    fn changed(&mut self, now: u32) {
        if !self.pending {
            self.first = now;
        }
        self.pending = true;
        self.changed = now;
        self.tries = 0;
    }
    fn remaining(&self, now: u32) -> Option<u32> {
        if !self.pending || self.tries >= 3 {
            return None;
        }
        let grace = 2000u32.saturating_sub(now.wrapping_sub(self.changed));
        let cap = 10000u32.saturating_sub(now.wrapping_sub(self.first));
        let retry = if self.tries == 0 {
            0
        } else {
            3000u32.saturating_sub(now.wrapping_sub(self.tried))
        };
        Some(grace.min(cap).max(retry))
    }
    fn completed(&mut self, now: u32, success: bool) {
        if success {
            self.pending = false;
            self.tries = 0;
        } else {
            self.tried = now;
            self.tries += 1;
        }
    }
}
#[cfg(test)]
mod autosave_tests {
    use super::*;
    #[test]
    fn deadlines_debounce_cap_wrap_and_bounded_retries() {
        let mut a = Autosave::default();
        assert_eq!(a.remaining(0), None);
        let start = u32::MAX - 999;
        a.changed(start);
        assert_eq!(a.remaining(start.wrapping_add(1999)), Some(1));
        assert_eq!(a.remaining(start.wrapping_add(2000)), Some(0));
        for dt in (1000..=9000).step_by(1000) {
            a.changed(start.wrapping_add(dt));
        }
        assert_eq!(a.remaining(start.wrapping_add(9999)), Some(1));
        assert_eq!(a.remaining(start.wrapping_add(10000)), Some(0));
        for dt in [10000, 13000, 16000] {
            assert_eq!(a.remaining(start.wrapping_add(dt)), Some(0));
            a.completed(start.wrapping_add(dt), false);
            assert_eq!(
                a.remaining(start.wrapping_add(dt + 1)),
                if dt == 16000 { None } else { Some(2999) }
            );
        }
        a.changed(20000);
        assert_eq!(a.remaining(22000), Some(0));
        a.completed(22000, true);
        assert_eq!(a.remaining(999999), None);
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Report {
    pub status: Status,
    pub pending: bool,
    pub unsaved: bool,
    pub erased: bool,
    pub exhausted: bool,
    pub slot: u8,
    pub generation: u32,
}
struct State<I: Io> {
    store: settings::Store,
    boot: Snapshot,
    flash: RuntimeFlash<I>,
    auto: Autosave,
    erased: bool,
    slot: u8,
    generation: u32,
}
impl<I: Io> State<I> {
    pub(crate) fn from_loaded(
        store: settings::Store,
        boot: Snapshot,
        flash: RuntimeFlash<I>,
    ) -> Self {
        let (slot, generation) = match store.status().selection {
            Selection::Active { slot, generation } => (slot.index() as u8, generation),
            _ => (1, 0),
        };
        Self {
            erased: false,
            slot,
            generation,
            store,
            boot,
            flash,
            auto: Autosave::default(),
        }
    }
    /// Live values from their owners; true when the config changed.
    fn observe(&mut self, policy: Policy, now: u32) -> bool {
        if self.store.policy() == policy {
            return false;
        }
        self.store.set_policy(policy);
        self.auto.changed(now);
        true
    }
    pub(crate) fn config(&self) -> settings::format::Config {
        self.store.policy().config()
    }
    pub(crate) fn next_save(&self, now: u32) -> Option<u32> {
        self.auto.remaining(now)
    }
    fn autosave(&mut self, now: u32) {
        let success = self.write().is_ok();
        self.auto.completed(now, success);
    }
    pub(crate) fn prepare_reboot(&mut self) -> Result<(), Failure> {
        // Save only a pending change; never write the defaults just because of a reboot.
        if self.auto.pending {
            self.save(self.store.policy())?;
        }
        Ok(())
    }
    fn sync(&mut self, policy: impl TryInto<Policy>) -> Result<(), Failure> {
        let switch = policy.try_into().map_err(|_| Failure::Argument)?;
        self.store.set_policy(
            self.store
                .policy()
                .with_switch(switch.masks(), switch.mirrors()),
        );
        Ok(())
    }
    pub(crate) fn health(&self) -> crate::health::Health {
        let h = self.store.status().health(
            self.store.unsaved(),
            self.auto.pending,
            self.auto.tries >= 3,
        );
        if matches!(
            h,
            crate::health::Health::SettingsReadError | crate::health::Health::StorageUnconfirmed
        ) {
            return h;
        }
        if self.erased {
            return crate::health::Health::RestartRequired;
        }
        h
    }
    #[cfg(test)]
    pub(crate) fn status(&self) -> Status {
        self.store.status()
    }
    pub(crate) fn save(&mut self, policy: impl TryInto<Policy>) -> Result<Saved, Failure> {
        self.sync(policy)?;
        let result = self.write();
        if result.is_ok() {
            self.auto.pending = false;
            self.auto.tries = 0;
        } else {
            // A failed explicit save goes on with the autosave retries.
            let now = crate::system::now_ms() as u32;
            if !self.auto.pending {
                self.auto.changed(now);
            }
            self.auto.tries = 1;
            self.auto.tried = now;
        }
        result
    }
    fn write(&mut self) -> Result<Saved, Failure> {
        // An uncertain earlier write is scanned again before another erase, for `config save`
        // as for the autosave. Live values stay authoritative.
        if self.store.status().needs_rescan {
            self.store
                .rescan(&mut self.flash)
                .map_err(|e| backend(e.source))?;
        }
        let result = self.store.save(&mut self.flash);
        self.refresh_selection();
        if result.is_ok() {
            self.erased = false;
        }
        result.map_err(save_failure)
    }
    fn refresh_selection(&mut self) {
        match self.store.status().selection {
            Selection::Active { slot, generation } => {
                self.slot = slot.index() as u8;
                self.generation = generation;
            }
            _ if !self.store.status().needs_rescan => {
                self.slot = 1;
                self.generation = 0;
            }
            _ => {}
        }
    }
    fn erase(&mut self) -> Result<(), Failure> {
        if self.store.status().needs_rescan {
            if let Err(error) = self.store.rescan(&mut self.flash) {
                return Err(backend(error.source));
            }
            self.refresh_selection();
        }
        let result = self.store.erase(&mut self.flash);
        self.refresh_selection();
        if result.is_ok() {
            self.auto = Autosave::default();
            self.erased = true;
        }
        result.map_err(save_failure)
    }
    fn report(&self) -> Report {
        Report {
            status: self.store.status(),
            pending: self.auto.pending,
            unsaved: self.store.unsaved(),
            erased: self.erased,
            exhausted: self.auto.tries >= 3,
            slot: self.slot,
            generation: self.generation,
        }
    }
    #[cfg(test)]
    pub(crate) fn rescan(&mut self, policy: impl TryInto<Policy>) -> Result<(), Failure> {
        self.sync(policy)?;
        let result = self
            .store
            .rescan(&mut self.flash)
            .map_err(|e| backend(e.source));
        self.refresh_selection();
        result
    }
    pub(crate) fn write_config(
        &mut self,
        out: &mut impl Write,
        policy: impl TryInto<Policy>,
    ) -> fmt::Result {
        self.sync(policy).map_err(|_| fmt::Error)?;
        let status = self.store.status();
        write!(
            out,
            "stat config.boot-state {}\r\nstat config.state {}\r\nstat config.slot-a {}\r\nstat config.slot-b {}\r\n",
            state_name(self.boot.0.selection),
            state_name(status.selection),
            status.pages[0].name(),
            status.pages[1].name()
        )?;
        match status.selection {
            Selection::Active { slot, generation } => write!(
                out,
                "stat config.generation {}\r\nstat config.slot {}\r\n",
                generation,
                if slot == Slot::A { "A" } else { "B" }
            )?,
            Selection::Defaults(_) => write!(
                out,
                "stat config.generation none\r\nstat config.slot none\r\n"
            )?,
        }
        write!(
            out,
            "stat config.unsaved {}\r\nstat config.needs-rescan {}\r\n",
            u8::from(self.store.unsaved()),
            u8::from(status.needs_rescan)
        )
    }
}
fn save_failure(error: SaveError<settings_flash::Error>) -> Failure {
    match error {
        SaveError::RescanRequired => Failure::RescanRequired,
        SaveError::GenerationExhausted => Failure::Generation,
        SaveError::Read(e) => backend(e.source),
        SaveError::Erase(e) | SaveError::Program(e) | SaveError::VerifyRead(e) => backend(e),
        SaveError::VerifyMismatch => Failure::Flash,
    }
}
/// One cooperative executor owns this object. No ISR accesses it and no borrow
/// escapes a synchronous call, including the non-yielding Flash transaction.
pub(crate) struct RuntimeSettings<I: Io> {
    state: core::cell::RefCell<State<I>>,
    changed: embassy_sync::signal::Signal<embassy_sync::blocking_mutex::raw::NoopRawMutex, ()>,
}

#[cfg(any(feature = "t1l", feature = "t1s"))]
pub(crate) trait Persistence {
    #[cfg(feature = "t1l")]
    fn t1l_applied(&self, config: crate::t1l_config::Config);
    #[cfg(feature = "t1s")]
    fn plca_intent(&self, config: crate::plca::Config);
}
#[cfg(any(feature = "t1l", feature = "t1s"))]
impl<I: Io> Persistence for RuntimeSettings<I> {
    #[cfg(feature = "t1l")]
    fn t1l_applied(&self, config: crate::t1l_config::Config) {
        self.observe_t1l(config, crate::system::now_ms() as u32);
    }
    #[cfg(feature = "t1s")]
    fn plca_intent(&self, config: crate::plca::Config) {
        self.observe_plca(config, crate::system::now_ms() as u32);
    }
}
impl<I: Io> RuntimeSettings<I> {
    pub(crate) fn from_loaded(
        store: settings::Store,
        boot: Snapshot,
        flash: RuntimeFlash<I>,
    ) -> Self {
        Self {
            state: core::cell::RefCell::new(State::from_loaded(store, boot, flash)),
            changed: embassy_sync::signal::Signal::new(),
        }
    }
    fn state(&self) -> core::cell::RefMut<'_, State<I>> {
        self.state.borrow_mut()
    }
    fn signal_if(&self, changed: bool) {
        if changed {
            self.changed.signal(());
        }
    }
    fn observe_config(&self, config: settings::format::Config, now: u32) {
        let changed = self.state().observe(Policy::from_config(config), now);
        self.signal_if(changed);
    }
    #[cfg(any(test, switching))]
    pub(crate) fn observe(&self, policy: Policy, now: u32) {
        let config = self.config().with_switch(policy.masks(), policy.mirrors());
        self.observe_config(config, now);
    }
    #[cfg(feature = "t1s")]
    pub(crate) fn observe_plca(&self, config: crate::plca::Config, now: u32) {
        self.observe_config(self.config().with_plca(config.bytes()), now);
    }
    #[cfg(any(test, feature = "t1l"))]
    pub(crate) fn observe_t1l(&self, config: crate::t1l_config::Config, now: u32) {
        self.observe_config(self.config().with_t1l(config.encode()), now);
    }
    #[cfg(any(test, term_relay))]
    pub(crate) fn observe_term(&self, value: u8, now: u32) {
        self.observe_config(self.config().with_term(value), now);
    }
    pub(crate) fn observe_mac(&self, value: [u8; 8], now: u32) {
        self.observe_config(self.config().with_mac(value), now);
    }
    pub(crate) fn report(&self) -> Report {
        self.state().report()
    }
    pub(crate) fn erase(&self) -> Result<(), Failure> {
        let result = self.state().erase();
        self.changed.signal(());
        result
    }
    pub(crate) fn config(&self) -> settings::format::Config {
        self.state().config()
    }
    pub(crate) fn health(&self) -> crate::health::Health {
        self.state().health()
    }
    #[cfg(test)]
    pub(crate) fn status(&self) -> Status {
        self.state().status()
    }
    #[cfg(test)]
    pub(crate) fn saved(&self) -> Policy {
        self.state().store.saved()
    }
    pub(crate) fn next_save(&self, now: u32) -> Option<u32> {
        self.state().next_save(now)
    }
    pub(crate) fn save(&self, policy: impl TryInto<Policy>) -> Result<Saved, Failure> {
        let result = self.state().save(policy);
        self.changed.signal(());
        result
    }
    #[cfg(test)]
    pub(crate) fn rescan(&self, policy: impl TryInto<Policy>) -> Result<(), Failure> {
        self.state().rescan(policy)
    }
    pub(crate) fn write_config(
        &self,
        out: &mut impl Write,
        policy: impl TryInto<Policy>,
    ) -> fmt::Result {
        self.state().write_config(out, policy)
    }
    pub(crate) fn prepare_reboot(&self) -> Result<(), Failure> {
        let result = self.state().prepare_reboot();
        self.changed.signal(());
        result
    }

    /// A change replaces the debounce wait; the first change still caps it at 10s.
    /// Explicit saves wake this same wait, even after the console disconnects.
    pub(crate) async fn run_with<F: core::future::Future<Output = ()>>(
        &self,
        now: impl Fn() -> u32,
        sleep: impl Fn(u32) -> F,
    ) -> ! {
        loop {
            match self.next_save(now()) {
                None => self.changed.wait().await,
                Some(ms) => {
                    if embassy_futures::select::select(self.changed.wait(), sleep(ms))
                        .await
                        .is_second()
                    {
                        self.state().autosave(now());
                    }
                }
            }
        }
    }
}

#[cfg(test)]
pub(crate) fn drive<I: Io>(settings: &RuntimeSettings<I>, now: u32) {
    use core::{
        future::Future,
        pin::pin,
        task::{Context, Waker},
    };
    // Run the actual task until its next nonzero delay or change wait.
    let mut task = pin!(settings.run_with(
        || now,
        |ms| async move {
            if ms != 0 {
                core::future::pending::<()>().await;
            }
        }
    ));
    assert!(
        task.as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
}

fn state_name(selection: Selection) -> &'static str {
    match selection {
        Selection::Active { .. } => "loaded",
        Selection::Defaults(reason) => match reason {
            DefaultReason::Unread => "unacquired",
            DefaultReason::ReadError => "read-error",
            DefaultReason::Blank => "blank",
            DefaultReason::Foreign => "foreign",
            DefaultReason::SchemaMismatch => "schema-mismatch",
            DefaultReason::CompositionMismatch => "composition-mismatch",
            DefaultReason::Corrupt => "corrupt",
        },
    }
}
