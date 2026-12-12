use super::{CaptureGuard, configure, startup};
use std::{env, io, path::PathBuf};

const DEFAULT_SECONDS: u64 = 90;
const LOG_ENV: &str = "VEYTRANE_DIAGNOSTIC_LOG";
const SECONDS_ENV: &str = "VEYTRANE_DIAGNOSTIC_SECONDS";

#[derive(clap::Args)]
pub struct Options {
    #[arg(
        long,
        value_name = "PATH",
        help = "Create a private diagnostic JSONL file at this absolute new path."
    )]
    diagnostic_log: Option<PathBuf>,
    #[arg(
        long,
        value_name = "SECONDS",
        requires = "diagnostic_log",
        help = "Stop diagnostic writes after this many seconds (default: 90)."
    )]
    diagnostic_seconds: Option<u64>,
}

impl Options {
    pub fn install(&self) -> io::Result<CaptureGuard> {
        if let Some(path) = self.diagnostic_log.as_deref() {
            let seconds = self.seconds();
            configure(path, seconds)?;
            startup(seconds);
        }
        Ok(CaptureGuard)
    }

    pub fn from_environment() -> io::Result<Self> {
        let diagnostic_log = env::var_os(LOG_ENV).map(PathBuf::from);
        let seconds = match env::var(SECONDS_ENV) {
            Ok(value) => Some(value),
            Err(env::VarError::NotPresent) => None,
            Err(env::VarError::NotUnicode(_)) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("{SECONDS_ENV} must be valid UTF-8"),
                ));
            }
        };
        if diagnostic_log.is_none() && seconds.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{SECONDS_ENV} requires {LOG_ENV}"),
            ));
        }
        let diagnostic_seconds = seconds
            .as_deref()
            .map(str::parse::<u64>)
            .transpose()
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("{SECONDS_ENV} must be an integer"),
                )
            })?;
        Ok(Self {
            diagnostic_log,
            diagnostic_seconds,
        })
    }

    fn seconds(&self) -> u64 {
        self.diagnostic_seconds.unwrap_or(DEFAULT_SECONDS)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct TestArgs {
        #[command(flatten)]
        diagnostic: Options,
    }

    #[test]
    fn diagnostic_options_are_opt_in_and_default_to_90_seconds() {
        let args = TestArgs::try_parse_from(["test"]).unwrap();
        assert!(args.diagnostic.diagnostic_log.is_none());
        assert_eq!(args.diagnostic.seconds(), 90);
    }

    #[test]
    fn diagnostic_seconds_requires_log() {
        assert!(TestArgs::try_parse_from(["test", "--diagnostic-seconds", "12"]).is_err());
    }

    #[test]
    fn diagnostic_log_uses_native_paths_and_explicit_seconds() {
        let path = std::env::temp_dir().join("veytrane-diagnostic-options.jsonl");
        let args = TestArgs::try_parse_from([
            "test",
            "--diagnostic-log",
            path.to_str().unwrap(),
            "--diagnostic-seconds",
            "12",
        ])
        .unwrap();
        assert_eq!(args.diagnostic.seconds(), 12);
    }
}
