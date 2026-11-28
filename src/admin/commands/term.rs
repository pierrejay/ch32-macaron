use super::*;
#[inline]
#[optimize(size)]
pub(super) fn parse_command(t: &[&str]) -> Command {
    Command::Term(crate::term::parse(&t[1..]))
}
#[inline]
#[optimize(size)]
pub(super) fn write_reply<I: crate::settings_flash::Io>(
    command: Command,
    settings: &crate::settings_runtime::RuntimeSettings<I>,
    mut out: &mut Response,
) -> fmt::Result {
    use Command::*;
    match command {
        Term(cmd) => crate::term_control::execute(cmd, &mut out).map(|changed| {
            if let Some(value) = changed {
                settings.observe_term(value, crate::system::now_ms() as u32);
            }
        }),
        _ => unreachable!(),
    }
}
