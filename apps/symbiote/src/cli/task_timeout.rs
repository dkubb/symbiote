//! ISO 8601 time limits for one try of a plan task.

use core::fmt;
use core::num::NonZeroU16;
use core::str::FromStr;

use symbiote_adapter_cli::CliTimeoutSecs;
#[cfg(verus_keep_ghost)]
use vstd::prelude::View;

verin::verus! {
    /// A hard limit in whole seconds, displayed as an ISO 8601 duration.
    /// Only the hard limit is stored. The soft limit can include half a second.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct TaskTimeout(CliTimeoutSecs);

    impl TaskTimeout {
        /// The underlying bounded duration.
        pub closed spec fn spec_seconds(self) -> CliTimeoutSecs {
            self.0
        }

        /// Return the worker and gate timeout.
        #[must_use]
        pub const fn seconds(self) -> (out: CliTimeoutSecs)
            ensures out == self.spec_seconds(),
        {
            self.0
        }

        /// Return the exact halfway point, including for odd numbers of seconds.
        #[must_use]
        pub const fn soft_limit_ms(self) -> (out: u64)
            ensures
                2 * out == self.spec_seconds()@ * 1_000,
                500 <= out <= 1_800_000,
        {
            self.0.as_millis() / 2
        }
    }
}

impl Default for TaskTimeout {
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl From<CliTimeoutSecs> for TaskTimeout {
    fn from(seconds: CliTimeoutSecs) -> Self {
        Self(seconds)
    }
}

impl serde::Serialize for TaskTimeout {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

impl<'de> serde::Deserialize<'de> for TaskTimeout {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        CliTimeoutSecs::deserialize(deserializer).map(Self)
    }
}

impl FromStr for TaskTimeout {
    type Err = &'static str;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        const ERROR: &str =
            "use whole hours, minutes and seconds from PT1S to PT1H, for example PT20M30S";
        let mut rest = raw.strip_prefix("PT").ok_or(ERROR)?;
        let mut total = 0u16;
        for (unit, scale) in [('H', 3_600), ('M', 60), ('S', 1)] {
            if let Some((digits, tail)) = rest.split_once(unit) {
                if !digits.bytes().all(|byte| byte.is_ascii_digit()) {
                    return Err(ERROR);
                }
                let value = digits.parse::<u16>().map_err(|_| ERROR)?;
                total = total.checked_add(value.checked_mul(scale).ok_or(ERROR)?).ok_or(ERROR)?;
                rest = tail;
            }
        }
        if !rest.is_empty() {
            return Err(ERROR);
        }
        let seconds =
            CliTimeoutSecs::try_new(NonZeroU16::new(total).ok_or(ERROR)?).map_err(|_| ERROR)?;
        Ok(Self(seconds))
    }
}

fn write_limit(f: &mut fmt::Formatter<'_>, millis: u64) -> fmt::Result {
    let hours = millis / 3_600_000;
    let minutes = millis / 60_000 % 60;
    let seconds = millis / 1_000 % 60;
    f.write_str("PT")?;
    if hours != 0 {
        write!(f, "{hours}H")?;
    }
    if minutes != 0 {
        write!(f, "{minutes}M")?;
    }
    if !millis.is_multiple_of(1_000) {
        write!(f, "{seconds}.5S")?;
    } else if seconds != 0 {
        write!(f, "{seconds}S")?;
    }
    Ok(())
}

impl fmt::Display for TaskTimeout {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_limit(f, self.0.as_millis())
    }
}

impl TaskTimeout {
    /// Default hard limit for fresh plans and older bindings.
    pub const DEFAULT: Self = Self(CliTimeoutSecs::MAX);

    /// Display the soft limit in the same units as the hard limit.
    #[must_use]
    pub fn soft_limit(self) -> impl fmt::Display {
        fmt::from_fn(move |f| write_limit(f, self.soft_limit_ms()))
    }
}

#[cfg(test)]
#[path = "../../tests/unit/task_timeout.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/property/task_timeout.rs"]
mod proptests;
