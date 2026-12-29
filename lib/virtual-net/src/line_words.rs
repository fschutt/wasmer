//! The words on the line between an engine and the program that runs it, the runner. `line.rs` has what they are for.
//!
//! Both sides say [`HELLO`] first. After that the engine says [`Question`]s and the runner [`Answer`]s. Numbers of more
//! than one byte are in network order. `line_words.txt` has an example of each word, byte by byte.

/// `AZLINE` and the version of these words, 1.
pub const HELLO: [u8; 8] = *b"AZLINE\0\x01";
/// The bytes of an answer, and of a question without its host.
pub const WORD: usize = 8;
pub const LONGEST_HOST: usize = 253;

/// What the engine says: 8 bytes, then the host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Question {
    /// Connect to a host. `host` is a name in small letters, or an address in its shortest form.
    Connect {
        number: u32,
        host: String,
        port: u16,
    },
    /// Take a port of the loopback, 0 for any. `number` is the name of the port from then on.
    Take {
        number: u32,
        host: String,
        port: u16,
    },
    /// The guest waits for visitors on the port with this number.
    Listens { taken: u32 },
    /// The guest needs the port with this number no more.
    Frees { taken: u32 },
}

impl Question {
    /// `None`: the host is longer than a name can be.
    pub fn to_bytes(&self) -> Option<Vec<u8>> {
        let (number, kind, host, port) = match self {
            Question::Connect { number, host, port } => (number, 1, host.as_str(), *port),
            Question::Take { number, host, port } => (number, 2, host.as_str(), *port),
            Question::Listens { taken } => (taken, 3, "", 0),
            Question::Frees { taken } => (taken, 4, "", 0),
        };
        if host.len() > LONGEST_HOST {
            return None;
        }
        let mut bytes = Vec::with_capacity(WORD + host.len());
        bytes.extend(number.to_be_bytes());
        bytes.extend([kind, host.len() as u8]);
        bytes.extend(port.to_be_bytes());
        bytes.extend(host.as_bytes());
        Some(bytes)
    }
}

/// What the runner says: 8 bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    /// The connection of question `number`. Its handle comes with these bytes.
    Here {
        number: u32,
    },
    /// The port of question `number`.
    Taken {
        number: u32,
        port: u16,
    },
    /// Somebody connected to the port with this number. The handle of the connection comes with these bytes.
    Visit {
        taken: u32,
    },
    No {
        number: u32,
        why: No,
    },
}

/// Why there is no connection or no port.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum No {
    Refused,
    PortInUse,
    TimedOut,
    NameNotKnown,
    TooMany,
}

impl No {
    const ALL: [No; 5] = [
        No::Refused,
        No::PortInUse,
        No::TimedOut,
        No::NameNotKnown,
        No::TooMany,
    ];

    fn from_byte(byte: u8) -> Option<No> {
        No::ALL.get(usize::from(byte).checked_sub(1)?).copied()
    }
}

impl Answer {
    /// `None`: these bytes are no word.
    pub fn from_bytes(bytes: [u8; WORD]) -> Option<Answer> {
        let [a, b, c, d, kind, why, high, low] = bytes;
        let number = u32::from_be_bytes([a, b, c, d]);
        let port = u16::from_be_bytes([high, low]);
        match (kind, why, port) {
            (1, 0, 0) => Some(Answer::Here { number }),
            (2, 0, 1..) => Some(Answer::Taken { number, port }),
            (3, 0, 0) => Some(Answer::Visit { taken: number }),
            (4, why, 0) => No::from_byte(why).map(|why| Answer::No { number, why }),
            _ => None,
        }
    }

    /// Whether a handle comes with the word.
    pub fn has_handle(self) -> bool {
        matches!(self, Answer::Here { .. } | Answer::Visit { .. })
    }
}

#[cfg(test)]
#[path = "line_words_test.rs"]
mod tests;
