//! The bridge builds exercise the same parser, family replies and stored config.
use crate::{
    management::{self, Build, Parser},
    routing::Router,
};
use core::mem::ManuallyDrop;

fn build() -> Build<'static> {
    Build {
        revision: "test",
        dirty: "0",
        date: "2026-11-03",
        time: "00:00:00",
    }
}
fn reply(
    settings: &mut crate::settings_runtime::RuntimeSettings<impl crate::settings_flash::Io>,
    router: &Router,
    line: &[u8],
) -> Vec<u8> {
    let mut parser = Parser::new();
    let command = line
        .iter()
        .find_map(|b| parser.push(*b))
        .expect("complete command");
    parser
        .error_reply(command)
        .unwrap_or_else(|| management::execute(command, router, [2; 6], &build(), settings))
        .bytes()
        .to_vec()
}
fn verify(present: &[u8], expected: &str, absent: &[&[u8]], link: &str) {
    let fixture = crate::settings_flash::tests::runtime_tests::Fixture::new();
    let mut settings = ManuallyDrop::new(fixture.load());
    let router = Router::new();
    let before = settings.config().0;
    assert_eq!(before.len(), 52);
    let text = String::from_utf8(reply(&mut settings, &router, present)).unwrap();
    assert!(text.contains(expected), "{text}");
    for command in absent {
        let family = core::str::from_utf8(command)
            .unwrap()
            .trim_start_matches('!')
            .split_ascii_whitespace()
            .next()
            .unwrap();
        assert_eq!(
            reply(&mut settings, &router, command),
            format!("{family} err unknown\r\n").as_bytes()
        );
        assert_eq!(
            settings.config().0,
            before,
            "absent command must not edit stored fields"
        );
    }
    // A bridge has no switch family: no edit reaches the stored switch fields.
    assert_eq!(
        reply(&mut settings, &router, b"!switch forward 0 1 0\n"),
        b"switch err unknown\r\n"
    );
    assert_eq!(settings.config().0, before);
    let status = String::from_utf8(
        management::test_execute(management::Command::Bridge, &router, [2; 6], &build(), &settings)
            .bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(status.starts_with("stat bridge.port0.name usb\r\n"), "{status}");
    assert!(status.contains(&format!("stat bridge.port1.name {link}\r\nstat bridge.port1.up 0\r\n")));
    let session = crate::usb_session::Session::new();
    #[cfg(feature = "t1s")]
    let plca = crate::plca::Control::new();
    let health = management::system_health(
        #[cfg(feature = "mac-port")]
        &crate::mac_diag::Snapshot::default(),
        &session,
        #[cfg(feature = "t1l")]
        &crate::t1l_config::Snapshot::EMPTY,
        #[cfg(feature = "t1s")]
        (&plca.stats.snapshot(), &plca.recovery.snapshot()),
        crate::health::Health::Saved,
    );
    let health = core::str::from_utf8(health.bytes()).unwrap();
    assert_eq!(
        health.contains("stat health.t1l "),
        cfg!(feature = "t1l")
    );
    assert_eq!(
        health.contains("stat health.mac "),
        cfg!(feature = "t1l")
    );
    assert_eq!(
        health.contains("stat health.term "),
        cfg!(feature = "t1s")
    );
}
#[cfg(all(feature = "t1l", not(feature = "t1s")))]
#[test]
fn t1l_console_reports_present_phy_and_refuses_t1s_without_changing_config() {
    crate::admin_usb_tests::exercise(60);
    verify(
        b"!t1l config\n",
        "t1l config end\r\n",
        &[b"!t1s plca\n", b"!term on\n", b"!t1s stats\n"],
        "rmii-t1l",
    );
}
#[cfg(all(feature = "t1s", not(feature = "t1l")))]
#[test]
fn t1s_console_reports_present_term_and_refuses_t1l_without_changing_config() {
    crate::admin_usb_tests::exercise(60);
    verify(
        b"!term status\n",
        "term state ",
        &[
            b"!t1l config\n",
            b"!mac status\n",
            b"!t1l config set an=1 role=auto level=1.0\n",
        ],
        "t1s",
    );
}
