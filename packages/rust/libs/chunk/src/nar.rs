use std::ops::Range;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NarError {
    BadMagic,
    Malformed { offset: u64 },
    Truncated,
    TrailingData,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum NarEvent {
    Framing(Range<usize>),
    Contents(Range<usize>),
    FileEnd,
}

#[derive(Clone, Copy)]
enum Next {
    Magic,
    Open,
    TypeKey,
    Kind,
    RegularKey,
    Executable,
    ContentsKey,
    Contents,
    TargetKey,
    Target,
    DirectoryKey,
    EntryOpen,
    NameKey,
    Name,
    NodeKey,
    EntryClose,
    NodeClose,
    End,
}

impl Next {
    fn token(self) -> Option<&'static [u8]> {
        Some(match self {
            Self::Magic => b"nix-archive-1",
            Self::Open | Self::EntryOpen => b"(",
            Self::TypeKey => b"type",
            Self::Executable => b"",
            Self::ContentsKey => b"contents",
            Self::TargetKey => b"target",
            Self::NameKey => b"name",
            Self::NodeKey => b"node",
            Self::NodeClose | Self::EntryClose => b")",
            _ => return None,
        })
    }

    fn max_value(self) -> u64 {
        if let Some(token) = self.token() {
            return token.len() as u64;
        }
        match self {
            Self::Kind | Self::RegularKey => 10,
            Self::DirectoryKey => 5,
            _ => u64::MAX,
        }
    }
}

enum StringPart {
    Length { bytes: [u8; 8], filled: usize },
    Value { remaining: u64, padding: usize },
    Padding(usize),
}

impl Default for StringPart {
    fn default() -> Self {
        Self::Length {
            bytes: [0; 8],
            filled: 0,
        }
    }
}

/// Streaming parser for the grammar emitted by Nix. Ranges refer to the
/// current input block. File contents and symlink targets are never copied.
pub struct NarParser {
    next: Next,
    part: StringPart,
    value: Vec<u8>,
    directories: Vec<Vec<u8>>,
    offset: u64,
    start: u64,
}

impl Default for NarParser {
    fn default() -> Self {
        Self {
            next: Next::Magic,
            part: StringPart::default(),
            value: Vec::new(),
            directories: Vec::new(),
            offset: 0,
            start: 0,
        }
    }
}

impl NarParser {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn feed(&mut self, data: &[u8]) -> Result<Vec<NarEvent>, NarError> {
        let mut pos = 0;
        let mut events = Vec::new();
        while pos < data.len() {
            self.advance_empty(&mut events)?;
            if matches!(self.next, Next::End) {
                return Err(NarError::TrailingData);
            }
            let (count, contents) = self.read_part(&data[pos..])?;
            if count != 0 {
                let range = pos..pos + count;
                events.push(if contents {
                    NarEvent::Contents(range)
                } else {
                    NarEvent::Framing(range)
                });
                pos += count;
                self.offset += count as u64;
            }
        }
        self.advance_empty(&mut events)?;
        Ok(events)
    }

    pub fn finish(&self) -> Result<(), NarError> {
        if matches!(self.next, Next::End) {
            Ok(())
        } else {
            Err(NarError::Truncated)
        }
    }

    fn error(&self) -> NarError {
        if matches!(self.next, Next::Magic) {
            NarError::BadMagic
        } else {
            NarError::Malformed { offset: self.start }
        }
    }

    fn read_part(&mut self, data: &[u8]) -> Result<(usize, bool), NarError> {
        match &mut self.part {
            StringPart::Length { bytes, filled } => {
                let count = (8 - *filled).min(data.len());
                bytes[*filled..*filled + count].copy_from_slice(&data[..count]);
                *filled += count;
                if *filled == 8 {
                    let len = u64::from_le_bytes(*bytes);
                    if len > self.next.max_value() {
                        return Err(self.error());
                    }
                    self.part = StringPart::Value {
                        remaining: len,
                        padding: (len.wrapping_neg() % 8) as usize,
                    };
                }
                Ok((count, false))
            }
            StringPart::Value { remaining, .. } => {
                let count = (*remaining).min(data.len() as u64) as usize;
                *remaining -= count as u64;
                let contents = matches!(self.next, Next::Contents);
                if !contents && !matches!(self.next, Next::Target) {
                    self.value.extend_from_slice(&data[..count]);
                }
                Ok((count, contents))
            }
            StringPart::Padding(remaining) => {
                let count = (*remaining).min(data.len());
                if data[..count].iter().any(|&byte| byte != 0) {
                    return Err(self.error());
                }
                *remaining -= count;
                Ok((count, false))
            }
        }
    }

    fn advance_empty(&mut self, events: &mut Vec<NarEvent>) -> Result<(), NarError> {
        if let StringPart::Value {
            remaining: 0,
            padding,
        } = self.part
        {
            if matches!(self.next, Next::Contents) {
                events.push(NarEvent::FileEnd);
            }
            self.part = StringPart::Padding(padding);
        }
        if let StringPart::Padding(0) = self.part {
            self.advance()?;
            self.part = StringPart::default();
            self.start = self.offset;
        }
        Ok(())
    }

    fn advance(&mut self) -> Result<(), NarError> {
        use Next::*;
        if self
            .next
            .token()
            .is_some_and(|expected| expected != self.value)
        {
            return Err(self.error());
        }
        self.next = match self.next {
            Magic => Open,
            Open => TypeKey,
            TypeKey => Kind,
            Kind => self.kind()?,
            RegularKey if self.value == b"executable" => Executable,
            RegularKey if self.value == b"contents" => Contents,
            Executable => ContentsKey,
            ContentsKey => Contents,
            Contents | Target => NodeClose,
            TargetKey => Target,
            DirectoryKey if self.value == b"entry" => EntryOpen,
            DirectoryKey if self.value == b")" => {
                self.directories.pop();
                self.node_finished()
            }
            EntryOpen => NameKey,
            NameKey => Name,
            Name => self.name()?,
            NodeKey => Open,
            EntryClose => DirectoryKey,
            NodeClose => self.node_finished(),
            RegularKey | DirectoryKey | End => return Err(self.error()),
        };
        self.value.clear();
        Ok(())
    }

    fn kind(&mut self) -> Result<Next, NarError> {
        match self.value.as_slice() {
            b"regular" => Ok(Next::RegularKey),
            b"symlink" => Ok(Next::TargetKey),
            b"directory" => {
                self.directories.push(Vec::new());
                Ok(Next::DirectoryKey)
            }
            _ => Err(self.error()),
        }
    }

    fn name(&mut self) -> Result<Next, NarError> {
        let previous = self
            .directories
            .last_mut()
            .expect("entry belongs to a directory");
        if self.value <= *previous
            || matches!(self.value.as_slice(), b"." | b"..")
            || self.value.iter().any(|&byte| matches!(byte, 0 | b'/'))
        {
            return Err(self.error());
        }
        std::mem::swap(previous, &mut self.value);
        Ok(Next::NodeKey)
    }

    fn node_finished(&self) -> Next {
        if self.directories.is_empty() {
            Next::End
        } else {
            Next::EntryClose
        }
    }
}
