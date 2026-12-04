//! Bounded output buffers and UTF-8 reassembly for process output.

use std::collections::VecDeque;

/// The most recent output of a process, at most `limit` bytes.
///
/// Chunks stay separate until a snapshot joins them, so each append costs
/// its own length rather than the whole buffer's.
pub(crate) struct OutputBuffer {
    chunks: VecDeque<String>,
    size: usize,
    /// Bytes written over the process's life; offsets count from here.
    total: u64,
    limit: usize,
}

impl OutputBuffer {
    /// Creates an empty buffer keeping at most `limit` bytes.
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            chunks: VecDeque::new(),
            size: 0,
            total: 0,
            limit,
        }
    }

    /// Appends `data` and returns the offset of its first byte.
    pub(crate) fn append(&mut self, data: &str) -> u64 {
        let offset = self.total;
        self.total += data.len() as u64;
        self.size += data.len();
        self.chunks.push_back(data.to_owned());
        while self.size > self.limit {
            let excess = self.size - self.limit;
            let Some(first) = self.chunks.front_mut() else {
                break;
            };
            if first.len() <= excess {
                self.size -= first.len();
                self.chunks.pop_front();
            } else {
                // Cut at the first character boundary past the excess, so the
                // buffer stays valid UTF-8 (it may keep up to 3 bytes less).
                let cut = (excess..=first.len())
                    .find(|&index| first.is_char_boundary(index))
                    .unwrap_or(first.len());
                first.drain(..cut);
                self.size -= cut;
            }
        }
        offset
    }

    /// Returns the buffered text, the offset of its first byte and the
    /// offset just past it.
    ///
    /// It leaves the chunks as they are: merging them would make every
    /// later trim move up to `limit` bytes.
    pub(crate) fn snapshot(&self) -> (String, u64, u64) {
        let joined: String = self.chunks.iter().map(String::as_str).collect();
        let start = self.total - joined.len() as u64;
        (joined, start, self.total)
    }
}

/// Turns a byte stream into whole UTF-8 characters, holding back a
/// character split across reads until the rest arrives.
#[derive(Default)]
pub(crate) struct Utf8Joiner {
    pending: Vec<u8>,
}

impl Utf8Joiner {
    /// Adds `bytes` and returns every complete character so far; invalid
    /// sequences become U+FFFD.
    pub(crate) fn push(&mut self, bytes: &[u8]) -> String {
        self.pending.extend_from_slice(bytes);
        let mut text = String::new();
        let mut rest: &[u8] = &self.pending;
        loop {
            match std::str::from_utf8(rest) {
                Ok(valid) => {
                    text.push_str(valid);
                    rest = &[];
                    break;
                }
                Err(error) => {
                    let (valid, after) = rest.split_at(error.valid_up_to());
                    text.push_str(&String::from_utf8_lossy(valid));
                    match error.error_len() {
                        // An unfinished character at the end: wait for more.
                        None => {
                            rest = after;
                            break;
                        }
                        Some(len) => {
                            text.push(char::REPLACEMENT_CHARACTER);
                            rest = after.get(len..).unwrap_or_default();
                        }
                    }
                }
            }
        }
        self.pending = rest.to_vec();
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffer_keeps_offsets_after_trimming() {
        let mut buffer = OutputBuffer::new(4);
        assert_eq!(buffer.append("abc"), 0);
        assert_eq!(buffer.append("def"), 3);
        assert_eq!(buffer.snapshot(), ("cdef".to_owned(), 2, 6));
        assert_eq!(buffer.append("g"), 6);
        assert_eq!(buffer.snapshot(), ("defg".to_owned(), 3, 7));
    }

    #[test]
    fn snapshot_leaves_chunks_separate() {
        let mut buffer = OutputBuffer::new(4);
        buffer.append("ab");
        buffer.append("cd");
        let _ = buffer.snapshot();
        assert_eq!(buffer.chunks.len(), 2);
        // Trimming after a snapshot cuts only the oldest chunk.
        buffer.append("e");
        assert_eq!(buffer.chunks, ["b", "cd", "e"]);
        assert_eq!(buffer.size, 4);
        assert_eq!(buffer.snapshot(), ("bcde".to_owned(), 1, 5));
    }

    #[test]
    fn buffer_trims_on_character_boundaries() {
        let mut buffer = OutputBuffer::new(4);
        buffer.append("中文");
        let (text, start, end) = buffer.snapshot();
        assert_eq!(text, "文");
        assert_eq!((start, end), (3, 6));
    }

    #[test]
    fn joiner_holds_back_a_split_character() {
        let mut joiner = Utf8Joiner::default();
        let bytes = "a中b".as_bytes();
        assert_eq!(joiner.push(&bytes[..2]), "a");
        assert_eq!(joiner.push(&bytes[2..3]), "");
        assert_eq!(joiner.push(&bytes[3..]), "中b");
    }

    #[test]
    fn joiner_replaces_invalid_bytes() {
        let mut joiner = Utf8Joiner::default();
        assert_eq!(joiner.push(b"a\xffb"), "a\u{fffd}b");
    }
}
