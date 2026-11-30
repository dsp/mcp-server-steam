//! Which currency a country's store prices are in.
//!
//! `GetItems` returns prices as bare minor units plus a display string, and
//! never the ISO currency code the domain model needs. The authoritative
//! answer comes from one cheap `appdetails` price lookup per country, which
//! does state the code and is remembered for the life of the process. Until
//! that lookup has succeeded, a built-in table stands in.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use tokio::time::Instant;

/// How long a guess is used before the store is asked again.
const RETRY_PROBE_AFTER: Duration = Duration::from_secs(300);

enum Known {
    /// Stated by the store itself.
    Confirmed(String),
    /// From the table, because the store could not be asked.
    Guessed { retry_at: Instant },
}

#[derive(Default)]
pub(super) struct Currencies(Mutex<HashMap<String, Known>>);

/// What is known about a country without asking.
pub(super) enum Lookup {
    Use(String),
    /// Nothing usable is remembered: ask the store.
    Probe,
}

impl Currencies {
    pub(super) fn lookup(&self, country: &str) -> Lookup {
        let known = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        match known.get(country) {
            Some(Known::Confirmed(code)) => Lookup::Use(code.clone()),
            Some(Known::Guessed { retry_at }) if Instant::now() < *retry_at => {
                Lookup::Use(guess(country).to_owned())
            }
            _ => Lookup::Probe,
        }
    }

    /// Records the probe's outcome and returns the currency to use.
    pub(super) fn learn(&self, country: &str, confirmed: Option<String>) -> String {
        let mut known = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        match confirmed {
            Some(code) => {
                known.insert(country.to_owned(), Known::Confirmed(code.clone()));
                code
            }
            None => {
                known.insert(
                    country.to_owned(),
                    Known::Guessed {
                        retry_at: Instant::now() + RETRY_PROBE_AFTER,
                    },
                );
                guess(country).to_owned()
            }
        }
    }
}

/// Countries with their own Steam currency.
const OWN_CURRENCY: &[(&str, &str)] = &[
    ("AE", "AED"),
    ("AU", "AUD"),
    ("BR", "BRL"),
    ("CA", "CAD"),
    ("CH", "CHF"),
    ("CL", "CLP"),
    ("CN", "CNY"),
    ("CO", "COP"),
    ("CR", "CRC"),
    ("GB", "GBP"),
    ("HK", "HKD"),
    ("ID", "IDR"),
    ("IL", "ILS"),
    ("IN", "INR"),
    ("JP", "JPY"),
    ("KR", "KRW"),
    ("KW", "KWD"),
    ("KZ", "KZT"),
    ("LI", "CHF"),
    ("MX", "MXN"),
    ("MY", "MYR"),
    ("NO", "NOK"),
    ("NZ", "NZD"),
    ("PE", "PEN"),
    ("PH", "PHP"),
    ("PL", "PLN"),
    ("QA", "QAR"),
    ("RU", "RUB"),
    ("SA", "SAR"),
    ("SG", "SGD"),
    ("TH", "THB"),
    ("TW", "TWD"),
    ("UA", "UAH"),
    ("UY", "UYU"),
    ("VN", "VND"),
    ("ZA", "ZAR"),
];

/// Countries Steam bills in euros: the euro area plus the European countries
/// whose own currency Steam does not support.
const EURO: &[&str] = &[
    "AD", "AL", "AT", "BA", "BE", "BG", "CY", "CZ", "DE", "DK", "EE", "ES", "FI", "FR", "GR", "HR",
    "HU", "IE", "IS", "IT", "LT", "LU", "LV", "MC", "ME", "MK", "MT", "NL", "PT", "RO", "RS", "SE",
    "SI", "SK", "SM", "VA",
];

/// Best guess for an upper-case country code. Steam bills every country
/// without a supported local currency in US dollars (several regional
/// dollar price lists exist, but the currency code is the same).
fn guess(country: &str) -> &'static str {
    if let Some((_, code)) = OWN_CURRENCY.iter().find(|(known, _)| *known == country) {
        code
    } else if EURO.contains(&country) {
        "EUR"
    } else {
        "USD"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guesses_cover_the_three_cases() {
        assert_eq!(guess("US"), "USD");
        assert_eq!(guess("DE"), "EUR");
        assert_eq!(guess("GB"), "GBP");
        assert_eq!(guess("AR"), "USD");
        assert_eq!(guess("ZZ"), "USD");
    }

    #[tokio::test(start_paused = true)]
    async fn a_confirmed_currency_replaces_the_guess_for_good() {
        let currencies = Currencies::default();
        assert!(matches!(currencies.lookup("DE"), Lookup::Probe));

        // The store could not be asked: guess, and ask again later.
        assert_eq!(currencies.learn("DE", None), "EUR");
        assert!(matches!(currencies.lookup("DE"), Lookup::Use(code) if code == "EUR"));
        tokio::time::advance(RETRY_PROBE_AFTER).await;
        assert!(matches!(currencies.lookup("DE"), Lookup::Probe));

        // The store's own answer wins over the table and is kept.
        assert_eq!(currencies.learn("DE", Some("CHF".to_owned())), "CHF");
        tokio::time::advance(RETRY_PROBE_AFTER * 100).await;
        assert!(matches!(currencies.lookup("DE"), Lookup::Use(code) if code == "CHF"));
    }
}
