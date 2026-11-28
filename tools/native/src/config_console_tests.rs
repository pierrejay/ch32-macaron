//! `config` console commands through the real parser, settings runtime and Flash backend.
use crate::{
    management::{self, Parser},
    routing::Router,
    settings::{Policy, Selection, Slot},
    settings_boot::Snapshot,
    settings_flash::tests::runtime_tests::Fixture,
};
fn reply(
    text: &str,
    router: &Router,
    settings: &crate::settings_runtime::RuntimeSettings<
        crate::settings_flash::tests::runtime_tests::SharedIo,
    >,
) -> Vec<u8> {
    let mut parser = Parser::new();
    let mut result = vec![];
    for b in format!("!config {text}\n").bytes() {
        if let Some(cmd) = parser.push(b) {
            if cmd == management::Command::Config {
                let pages = management::Pages::Config;
                let mut out = management::Response::empty();
                for page in 0..pages.count() {
                    pages.format(page, &mut out, cmd, router, [0; 6], &super::admin_usb_tests::reference_build(), settings);
                    assert!(!out.bytes().starts_with(b"console err"));
                    result.extend_from_slice(out.bytes());
                }
                continue;
            }
            let out = parser.error_reply(cmd).unwrap_or_else(|| {
                management::execute(
                    cmd,
                    router,
                    [0; 6],
                    &super::admin_usb_tests::reference_build(),
                    settings,
                )
            });
            result.extend_from_slice(out.bytes());
        }
    }
    result
}
#[test]
fn erase_preserves_live_state_rescans_uncertainty_and_cancels_autosave() {
    for error in [false, true] {
        let f = Fixture::new();
        f.reference_pages(1);
        let s = f.load();
        let router = Router::from_boot(s.saved());
        s.observe_term(1, 0);
        s.observe_mac([1, 2, 1, 2, 3, 4, 5, 0], 0);
        f.reference_erase_error(error);
        assert_eq!(
            reply("erase", &router, &s),
            if error {
                b"config erase err flash\r\n".as_slice()
            } else {
                b"config erase ok\r\n".as_slice()
            }
        );
        assert_eq!(s.config().term(), 1);
        assert_eq!(s.config().switch(), Policy::DEFAULT.config().switch());
        if error {
            assert!(s.status().needs_rescan);
            assert_eq!(f.erased_slots(), [Slot::A]);
            assert!(matches!(
                f.load().status().selection,
                Selection::Active {
                    slot: Slot::B,
                    generation: 8
                }
            ));
            f.reference_erase_error(false);
            assert_eq!(reply("erase", &router, &s), b"config erase ok\r\n");
            assert_eq!(f.erased_slots(), [Slot::A, Slot::A, Slot::B]);
        } else {
            assert_eq!(f.erased_slots(), [Slot::A, Slot::B]);
        }
        assert!(!s.status().needs_rescan);
        assert!(s.report().erased);
        assert_eq!(s.config().mac(), [0; 8]);
        assert_eq!(s.next_save(10000), None);
        crate::settings_runtime::drive(&s, 10000);
        assert_eq!(f.program_count(), 0);
        assert_eq!(f.load().config(), Policy::DEFAULT.config());
        assert_eq!(s.health(), crate::health::Health::RestartRequired);
    }
}

#[test]
fn the_config_report_is_cached() {
    let f = Fixture::new();
    let s = f.load();
    assert!(matches!(
        s.save(Policy::DEFAULT),
        Ok(crate::settings::Saved::Written { .. })
    ));
    let reads = f.read_count();
    let _ = s.report();
    assert_eq!(reads, f.read_count());
    assert_eq!(
        s.save(Policy::DEFAULT),
        Ok(crate::settings::Saved::Unchanged)
    );
}
#[test]
fn erase_rejects_a_page_left_from_another_firmware() {
    // Corrupt, other schema, other composition: none is valid here, none is erased.
    for kind in [2, 3, 4] {
        let f = Fixture::new();
        f.reference_pages(kind);
        let s = f.load();
        f.reference_fault(2);
        assert!(s.erase().is_err());
        assert!(s.status().needs_rescan);
        assert!(!s.report().erased);
    }
}
#[test]
fn erase_requires_readback_and_accepts_the_wch_non_ff_blank_pattern() {
    for mode in [2, 3] {
        let f = Fixture::new();
        f.reference_pages(6);
        let s = f.load();
        f.reference_fault(mode);
        let result = s.erase();
        assert_eq!(result.is_ok(), mode == 3);
        assert_eq!(f.erased_slots(), [Slot::B, Slot::A]);
        if mode == 2 {
            assert!(s.status().needs_rescan);
            assert!(!s.report().erased);
        } else {
            assert!(s.report().erased);
            assert_eq!(s.report().generation, 0);
            assert_eq!(f.load().config(), Policy::DEFAULT.config());
        }
    }
}
