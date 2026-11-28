use super::*;
// Each variant owns only the snapshot needed by this report. Formatting is
// synchronous; no router borrow survives a packet send.
pub(crate) enum Pages {
    Ready,
    Command,
    Config,
    #[cfg(switching)]
    Fdb(crate::fdb::Snapshot),
    #[cfg(switching)]
    Switch([PortTotals; 3]),
    #[cfg(not(switching))]
    Bridge([PortTotals; 3]),
    System(crate::system::Snapshot),
}
impl Pages {
    pub(crate) fn count(&self) -> usize {
        match self {
            Self::Config => config::PAGES,
            #[cfg(switching)]
            Self::Switch(_) => SWITCH_PAGES,
            #[cfg(not(switching))]
            Self::Bridge(_) => BRIDGE_PAGES,
            #[cfg(switching)]
            Self::Fdb(rows) => fdb_pages(rows),
            Self::System(..) => 2,
            _ => 1,
        }
    }
}

impl Pages {
    #[optimize(size)]
    pub(crate) fn format<I: crate::settings_flash::Io>(
        &self,
        page: usize,
        response: &mut Response,
        command: Command,
        router: &Router,
        mac: [u8; 6],
        build: &Build<'_>,

        settings: &crate::settings_runtime::RuntimeSettings<I>,
    ) {
        match self {
            Pages::Ready => {}
            Pages::Config => *response = config::page(router, settings, page),
            #[cfg(switching)]
            Pages::Fdb(rows) => *response = fdb_page(rows, page),
            #[cfg(switching)]
            Pages::Switch(totals) => *response = switch_page(router, totals, page),
            #[cfg(not(switching))]
            Pages::Bridge(totals) => *response = bridge_page(router, totals, page),
            Pages::System(snapshot) => *response = system_stats_page(*snapshot, page),
            _ => *response = execute(command, router, mac, &build, settings),
        }
    }
}
