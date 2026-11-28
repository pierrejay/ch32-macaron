use super::*;
#[inline]
#[optimize(size)]
pub(super) fn parse_command(w: &[W], t: &[&str]) -> Command {
    use Command::*;
    match w {
        [_, W::Status] => T1lStatus,
        [_, W::Diagnostics] => T1lDiagnostics,
        [_, W::Config] => T1lConfig,
        [_, W::Config, W::Set, ..] => match crate::t1l_config::Config::parse(&t[3..]) {
            Ok(c) => T1lSet(c),
            Err(e) => T1lError(
                "config set",
                match e {
                    crate::t1l_config::ParseError::Arg => "arg",
                    crate::t1l_config::ParseError::Invalid => "invalid",
                },
            ),
        },
        [_, verb @ (W::Config | W::Status | W::Diagnostics), ..] => T1lError(verb.text(), "arg"),
        _ => Unsupported,
    }
}

#[cfg(test)]
mod t1l_stats_tests {
    use super::*;
    #[test]
    fn t1l_commands_are_admitted() {
        for line in [
            "!t1l config",
            "!t1l status",
            "!t1l diagnostics",
            "!t1l config set an=1 role=preferred-master level=1.0",
        ] {
            assert!(!matches!(
                parse(line.as_bytes()),
                Command::Invalid | Command::Unsupported
            ));
        }
    }
}

pub(crate) async fn execute_t1l(
    control: &crate::t1l_control::Control,
    config: crate::t1l_config::Config,
    out: &mut Response,
) {
    let result = match control.submit(config) {
        Err(e) => Err(e),
        Ok(()) => {
            if control.completed().await {
                Ok(())
            } else {
                Err("io")
            }
        }
    };
    match result {
        Ok(()) => {
            let _ = out.write_str("t1l config set ok\r\n");
        }
        Err(e) => {
            let _ = write!(out, "t1l config set err {e}\r\n");
        }
    }
}
#[inline]
#[optimize(size)]
pub(super) fn write_reply(command: Command, mut out: &mut Response) -> fmt::Result {
    use Command::*;
    match command {
        T1lConfig => crate::t1l_control::control()
            .snapshot()
            .config(&mut out)
            .and_then(|_| out.write_str("t1l config end\r\n")),

        T1lStatus => crate::t1l_control::control().snapshot().status(&mut out),

        T1lDiagnostics => crate::t1l_control::control()
            .snapshot()
            .diagnostics(&mut out),

        T1lError(verb, reason) => write!(out, "t1l {verb} err {reason}\r\n"),

        _ => unreachable!(),
    }
}
