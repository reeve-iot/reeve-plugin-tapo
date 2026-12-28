use std::fmt;
use std::time::Duration;

use tapo::{Error, TapoResponseError};

const LONG_HOLD: Duration = Duration::from_secs(60 * 60);
const ACCOUNT_HOLD: Duration = Duration::from_secs(30 * 60);
const SHORT_HOLD: Duration = Duration::from_secs(15 * 60);

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Trouble {
    WrongAccount,
    Locked,
    LoginRefused,
    Unsupported(String),
    SessionEnded,
    Refused(String),
    Unreachable,
    Damaged,
    Unknown,
}

impl Trouble {
    pub fn hold(&self) -> Option<Duration> {
        match self {
            Trouble::Locked => Some(LONG_HOLD),
            Trouble::WrongAccount => Some(ACCOUNT_HOLD),
            Trouble::LoginRefused | Trouble::Unsupported(_) => Some(SHORT_HOLD),
            _ => None,
        }
    }
}

impl fmt::Display for Trouble {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Trouble::WrongAccount => {
                "it rejected the TP-Link account; check the e-mail and the password, in which upper and lower case count"
            }
            Trouble::Locked => {
                "it has locked itself after too many failed logins; check the e-mail and the password, it is asked again in an hour"
            }
            Trouble::LoginRefused => {
                "it refused the login; turn Third-Party Compatibility off in the Tapo app (Me, Third-Party Services), or off and on again"
            }
            Trouble::Unsupported(reason) => reason,
            Trouble::SessionEnded => "it ended the session",
            Trouble::Refused(reason) => return write!(f, "it refused the request ({reason})"),
            Trouble::Unreachable => "it does not answer",
            Trouble::Damaged => "its answer cannot be read",
            Trouble::Unknown => "the connection failed",
        })
    }
}

impl From<Error> for Trouble {
    fn from(error: Error) -> Trouble {
        match error {
            Error::Tapo(TapoResponseError::Unauthorized { kind, .. }) => match kind {
                "SESSION_TIMEOUT" | "SESSION_EXPIRED" => Trouble::SessionEnded,
                "TPAP_AUTH_ATTEMPTS_LIMIT" => Trouble::Locked,
                "FORBIDDEN" => Trouble::LoginRefused,
                _ => Trouble::WrongAccount,
            },
            Error::Tapo(TapoResponseError::DeviceError { code: _, kind: "TPAP_SESSION_INVALID" }) => Trouble::SessionEnded,
            Error::Tapo(TapoResponseError::DeviceError { code, kind }) => Trouble::Refused(format!("{kind}, {code}")),
            Error::Tapo(_) | Error::Serde(_) => Trouble::Damaged,
            Error::UnsupportedProtocol { protocol: "AES", .. } => {
                Trouble::Unsupported("its firmware offers only the old login; update it in the Tapo app".to_owned())
            }
            Error::UnsupportedProtocol { protocol, .. } => {
                Trouble::Unsupported(format!("it asks for a kind of {protocol} login that is not supported"))
            }
            Error::Http(_) => Trouble::Unreachable,
            _ => Trouble::Unknown,
        }
    }
}
