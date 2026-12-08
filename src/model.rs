//! Domain vocabulary: channels, radio buttons, and the one request type shared
//! by `POST /command`, WebSocket text frames, and `somfy remote`.

use anyhow::{anyhow, Error};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

/// A virtual RTS remote: one blind (`L1`–`L4`) or the group (`ALL`).
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Channel {
    L1,
    L2,
    L3,
    L4,
    #[serde(rename = "ALL")]
    All,
}

impl Channel {
    pub const EVERY: [Self; 5] = [Self::L1, Self::L2, Self::L3, Self::L4, Self::All];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::L1 => "L1",
            Self::L2 => "L2",
            Self::L3 => "L3",
            Self::L4 => "L4",
            Self::All => "ALL",
        }
    }

    pub const fn next(self) -> Self {
        match self {
            Self::L1 => Self::L2,
            Self::L2 => Self::L3,
            Self::L3 => Self::L4,
            Self::L4 => Self::All,
            Self::All => Self::L1,
        }
    }

    /// The blinds this channel moves.
    pub const fn blinds(self) -> &'static [Blind] {
        match self {
            Self::L1 => &[Blind::B1],
            Self::L2 => &[Blind::B2],
            Self::L3 => &[Blind::B3],
            Self::L4 => &[Blind::B4],
            Self::All => &Blind::EVERY,
        }
    }
}

/// One of the four blinds, each paired to its own channel.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Blind {
    B1,
    B2,
    B3,
    B4,
}

impl Blind {
    pub const EVERY: [Self; 4] = [Self::B1, Self::B2, Self::B3, Self::B4];

    /// Position in per-blind arrays.
    pub const fn index(self) -> usize {
        self as usize
    }

    /// 1–4, as users and HomeKit names count them.
    pub const fn number(self) -> u8 {
        self as u8 + 1
    }

    /// The channel that addresses this blind alone.
    pub const fn channel(self) -> Channel {
        match self {
            Self::B1 => Channel::L1,
            Self::B2 => Channel::L2,
            Self::B3 => Channel::L3,
            Self::B4 => Channel::L4,
        }
    }
}

impl fmt::Display for Channel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Channel {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self, Error> {
        Self::EVERY
            .into_iter()
            .find(|c| c.as_str() == s)
            .ok_or_else(|| anyhow!("invalid channel {s:?}; expected L1, L2, L3, L4 or ALL"))
    }
}

/// A position from 0 (closed) to 100 (open). Out-of-range values cannot exist.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "u8", into = "u8")]
pub struct Percent(u8);

impl Percent {
    pub const CLOSED: Self = Self(0);
    pub const OPEN: Self = Self(100);

    pub const fn get(self) -> u8 {
        self.0
    }

    /// `value`, capped at 100.
    pub const fn saturating(value: u8) -> Self {
        Self(if value > 100 { 100 } else { value })
    }
}

impl TryFrom<u8> for Percent {
    type Error = Error;
    fn try_from(value: u8) -> Result<Self, Error> {
        if value <= 100 {
            Ok(Self(value))
        } else {
            Err(anyhow!("position {value} is not between 0 and 100"))
        }
    }
}

impl From<Percent> for u8 {
    fn from(value: Percent) -> Self {
        value.0
    }
}

impl FromStr for Percent {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self, Error> {
        s.parse::<u8>()?.try_into()
    }
}

/// A button on a virtual RTS remote.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Button {
    Up,
    Down,
    Stop,
    Prog,
    /// `Prog` held long enough (20 frames) to put a motor into pair-listen.
    ProgLong,
}

impl Button {
    /// Control nibble of the RTS frame.
    pub const fn code(self) -> u8 {
        match self {
            Self::Stop => 0x1,
            Self::Up => 0x2,
            Self::Down => 0x4,
            Self::Prog | Self::ProgLong => 0x8,
        }
    }

    /// Frame repetitions on the air.
    pub const fn frames(self) -> usize {
        match self {
            Self::ProgLong => 20,
            Self::Up | Self::Down | Self::Stop | Self::Prog => 4,
        }
    }
}

/// Everything a client can ask for. On the wire it is a JSON object tagged by
/// `command`, e.g. `{"command":"target","channel":"L2","value":50}`. A channel
/// left out means the current selection; pairing always names its channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, clap::Subcommand)]
#[serde(tag = "command", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    /// Open the channel's blinds
    Up { channel: Option<Channel> },
    /// Close the channel's blinds
    Down { channel: Option<Channel> },
    /// Stop (or go to the "my" position)
    Stop { channel: Option<Channel> },
    /// Select a channel, or advance to the next one
    Select { channel: Option<Channel> },
    /// Pair or unpair the virtual remote with a motor in programming mode
    Prog { channel: Channel },
    /// Long prog burst that puts a motor into pair-listen (Pi as master remote)
    ProgLong { channel: Channel },
    /// Move to a position: 0 = closed, 100 = open
    Target { value: Percent, channel: Option<Channel> },
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{from_str, json, to_value};

    #[test]
    fn channel_spellings_round_trip() {
        for c in Channel::EVERY {
            assert_eq!(c.as_str().parse::<Channel>().unwrap(), c);
            assert_eq!(to_value(c).unwrap(), json!(c.as_str()));
        }
        assert!("l1".parse::<Channel>().is_err());
    }

    #[test]
    fn requests_parse_from_the_wire() {
        let parse = |s| from_str::<Request>(s);
        assert_eq!(
            parse(r#"{"command":"target","channel":"L2","value":50}"#).unwrap(),
            Request::Target { value: Percent(50), channel: Some(Channel::L2) }
        );
        assert_eq!(parse(r#"{"command":"up"}"#).unwrap(), Request::Up { channel: None });
        assert_eq!(parse(r#"{"command":"select","channel":null}"#).unwrap(), Request::Select { channel: None });
        assert_eq!(
            parse(r#"{"command":"prog_long","channel":"ALL"}"#).unwrap(),
            Request::ProgLong { channel: Channel::All }
        );
        for bad in [
            r#"{"command":"prog"}"#,
            r#"{"command":"target","value":101}"#,
            r#"{"command":"target"}"#,
            r#"{"command":"up","value":3}"#,
            r#"{"command":"toggle"}"#,
        ] {
            assert!(parse(bad).is_err(), "{bad} should be rejected");
        }
    }

    #[test]
    fn requests_serialize_to_the_same_shape() {
        let request = Request::Target { value: Percent(5), channel: None };
        assert_eq!(to_value(request).unwrap(), json!({"command": "target", "value": 5, "channel": null}));
    }
}
