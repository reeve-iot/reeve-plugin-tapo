use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

use crate::addresses::may_be_a_device;

const EMAIL: &str = "email";
const PASSWORD: &str = "password";
const DISCOVERY: &str = "discovery";
const ADDRESSES: &str = "addresses";
const POLL_SECONDS: &str = "pollSeconds";

const MOST_ADDRESSES: usize = 64;
const USUAL_POLL: u64 = 5;
const SHORTEST_POLL: u64 = 2;
const LONGEST_POLL: u64 = 3600;

#[derive(Clone, PartialEq, Eq)]
pub struct Account {
    pub email: String,
    pub password: String,
}

impl fmt::Debug for Account {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Account(***)")
    }
}

#[derive(Clone, Debug)]
pub struct Config {
    pub account: Account,
    pub searches: bool,
    pub addresses: Vec<String>,
    pub poll: Duration,
}

impl Config {
    pub fn read(fields: &BTreeMap<String, String>) -> Result<Config, String> {
        let field = |name: &str| fields.get(name).map(String::as_str).unwrap_or_default();
        let account = Account { email: field(EMAIL).trim().to_owned(), password: field(PASSWORD).to_owned() };
        if account.email.is_empty() || account.password.is_empty() {
            return Err(format!("Enter the {EMAIL} and the {PASSWORD} of the TP-Link account the devices were set up with."));
        }
        let searches = match field(DISCOVERY) {
            "" | "search" => true,
            "listed" => false,
            other => return Err(format!("{DISCOVERY} must be search or listed, not '{other}'.")),
        };
        let addresses: Vec<String> =
            field(ADDRESSES).split(',').map(str::trim).filter(|address| !address.is_empty()).map(str::to_owned).collect();
        if let Some(address) = addresses.iter().find(|address| !is_address(address)) {
            return Err(format!("{ADDRESSES}: '{address}' is not the address of a device, such as 192.0.2.30."));
        }
        if addresses.len() > MOST_ADDRESSES {
            return Err(format!("{ADDRESSES} takes at most {MOST_ADDRESSES} addresses."));
        }
        if !searches && addresses.is_empty() {
            return Err(format!("{ADDRESSES} is empty, and {DISCOVERY} allows only the listed ones."));
        }
        let poll = match field(POLL_SECONDS) {
            "" => USUAL_POLL,
            text => text.parse().map_err(|_| format!("{POLL_SECONDS} must be a whole number."))?,
        };
        if poll > LONGEST_POLL {
            return Err(format!("{POLL_SECONDS} must be at most {LONGEST_POLL}."));
        }
        Ok(Config { account, searches, addresses, poll: Duration::from_secs(poll.max(SHORTEST_POLL)) })
    }
}

fn is_address(address: &str) -> bool {
    let last = address.rsplit('.').next().unwrap_or(address);
    let looks_like_a_number = last.to_ascii_lowercase().starts_with("0x") || last.chars().all(|c| c.is_ascii_digit());
    if looks_like_a_number { address.parse().is_ok_and(may_be_a_device) } else { address.split('.').all(is_label) }
}

fn is_label(label: &str) -> bool {
    let is_framed = label.starts_with('-') || label.ends_with('-');
    !label.is_empty() && !is_framed && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(changes: &[(&str, &str)]) -> Result<Config, String> {
        let mut fields =
            BTreeMap::from([(EMAIL.to_owned(), "me@example.com".to_owned()), (PASSWORD.to_owned(), "secret".to_owned())]);
        fields.extend(changes.iter().map(|(name, value)| ((*name).to_owned(), (*value).to_owned())));
        Config::read(&fields)
    }

    #[test]
    fn an_account_is_enough() {
        let config = read(&[]).unwrap();

        assert!(config.searches && config.addresses.is_empty());
        assert_eq!(config.account, Account { email: "me@example.com".into(), password: "secret".into() });
    }

    #[test]
    fn addresses_are_separated_by_commas() {
        let config = read(&[(DISCOVERY, "listed"), (ADDRESSES, " 192.0.2.30, plug.example ,")]).unwrap();

        assert!(!config.searches);
        assert_eq!(config.addresses, ["192.0.2.30", "plug.example"]);
    }

    #[test]
    fn a_wrong_field_is_named() {
        for (field, value) in [
            (EMAIL, ""),
            (PASSWORD, ""),
            (DISCOVERY, "cloud"),
            (DISCOVERY, "listed"),
            (ADDRESSES, "0x7f.0.0.1"),
            (ADDRESSES, "224.0.0.1"),
            (ADDRESSES, "127.0.0.1"),
            (ADDRESSES, "169.254.169.254"),
            (ADDRESSES, "::ffff:192.0.2.30"),
            (ADDRESSES, "http://192.0.2.30"),
            (POLL_SECONDS, "soon"),
            (POLL_SECONDS, "3601"),
        ] {
            let refusal = read(&[(field, value)]).map(drop).expect_err(value);
            assert!(refusal.contains(field), "{refusal}");
        }
    }

    #[test]
    fn a_hasty_poll_is_slowed_down() {
        assert_eq!(read(&[(POLL_SECONDS, "0")]).unwrap().poll, Duration::from_secs(SHORTEST_POLL));
    }

    #[test]
    fn the_account_is_never_shown() {
        let text = format!("{:?}", read(&[]).unwrap());

        assert!(!text.contains("secret") && !text.contains("me@example.com"), "{text}");
    }
}
