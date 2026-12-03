/// Stateful OSC byte scanner for modern shell-integration sequences (OSC 7 & OSC 133)
/// that `alacritty_terminal` does not surface directly via its `Event` enum.

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OscEvent {
    Cwd(String),
    PromptStart,
    CommandOutputStart,
    CommandFinished(Option<i32>),
}

#[derive(Debug, Default)]
pub struct OscScanner {
    state: ScanState,
    buf: Vec<u8>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum ScanState {
    #[default]
    Ground,
    Escape,
    OscBody,
    OscEscape,
}

const MAX_OSC_LEN: usize = 8192;

impl OscScanner {
    /// Scan bytes and return `(end_byte_offset, OscEvent)` pairs so the caller can
    /// advance the terminal state machine up to each exact OSC boundary.
    pub fn scan(&mut self, bytes: &[u8]) -> Vec<(usize, OscEvent)> {
        let mut events = Vec::new();
        for (idx, &b) in bytes.iter().enumerate() {
            match self.state {
                ScanState::Ground => {
                    if b == 0x1b {
                        self.state = ScanState::Escape;
                    }
                }
                ScanState::Escape => {
                    if b == b']' {
                        self.buf.clear();
                        self.state = ScanState::OscBody;
                    } else if b == 0x1b {
                        self.state = ScanState::Escape;
                    } else {
                        self.state = ScanState::Ground;
                    }
                }
                ScanState::OscBody => {
                    if b == 0x07 {
                        if let Some(ev) = parse_osc(&self.buf) {
                            events.push((idx + 1, ev));
                        }
                        self.buf.clear();
                        self.state = ScanState::Ground;
                    } else if b == 0x1b {
                        self.state = ScanState::OscEscape;
                    } else if self.buf.len() < MAX_OSC_LEN {
                        self.buf.push(b);
                    } else {
                        self.buf.clear();
                        self.state = ScanState::Ground;
                    }
                }
                ScanState::OscEscape => {
                    if b == b'\\' {
                        if let Some(ev) = parse_osc(&self.buf) {
                            events.push((idx + 1, ev));
                        }
                        self.buf.clear();
                        self.state = ScanState::Ground;
                    } else if b == b']' {
                        self.buf.clear();
                        self.state = ScanState::OscBody;
                    } else {
                        self.buf.clear();
                        self.state = ScanState::Ground;
                    }
                }
            }
        }
        events
    }
}

fn parse_osc(raw: &[u8]) -> Option<OscEvent> {
    let text = std::str::from_utf8(raw).ok()?;
    let (code, payload) = text.split_once(';')?;
    match code {
        "7" => parse_osc7_cwd(payload).map(OscEvent::Cwd),
        "133" => {
            let mut parts = payload.split(';');
            match parts.next()? {
                "A" => Some(OscEvent::PromptStart),
                "C" => Some(OscEvent::CommandOutputStart),
                "D" => {
                    let exit_code = parts.next().and_then(|s| s.parse::<i32>().ok());
                    Some(OscEvent::CommandFinished(exit_code))
                }
                _ => None,
            }
        }
        _ => None,
    }
}

fn parse_osc7_cwd(uri: &str) -> Option<String> {
    let rest = uri.strip_prefix("file://")?;
    let path_start = rest.find('/')?;
    let encoded_path = &rest[path_start..];
    Some(percent_decode(encoded_path))
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}
