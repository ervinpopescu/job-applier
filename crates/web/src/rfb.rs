const MAX_RFB_BUFFER_SIZE: usize = 1024 * 1024;

#[derive(Debug)]
pub struct RfbParseError;

#[derive(Default)]
pub struct RfbClientParser {
    phase: Phase,
    buffer: Vec<u8>,
    buffered_authorization: Option<bool>,
    server_phase: ServerPhase,
    server_buffer: Vec<u8>,
    server_version: Option<[u8; 12]>,
    offered_security_types: Option<Vec<u8>>,
    vnc_challenge_received: bool,
    security_result_received: bool,
}

#[derive(Default, PartialEq)]
enum Phase {
    #[default]
    Version,
    SecuritySelection,
    VncAuthResponse,
    ClientInit,
    Initialized,
    Rejected,
}

#[derive(Default, PartialEq)]
enum ServerPhase {
    #[default]
    Version,
    SecurityOffer,
    AwaitSelection,
    VncChallenge,
    SecurityResult,
    Complete,
    Rejected,
}

pub fn viewer_input_authorized(
    viewer_owner: &str,
    takeover_active: bool,
    takeover_owner: Option<&str>,
) -> bool {
    takeover_active && !viewer_owner.is_empty() && takeover_owner == Some(viewer_owner)
}

impl RfbClientParser {
    pub fn observe_server(&mut self, data: &[u8]) -> Result<(), RfbParseError> {
        if self.phase == Phase::Rejected || self.server_phase == ServerPhase::Rejected {
            return Err(RfbParseError);
        }
        if self.server_phase == ServerPhase::Complete {
            return Ok(());
        }
        self.server_buffer.extend_from_slice(data);
        if self.server_buffer.len() > MAX_RFB_BUFFER_SIZE {
            self.reject();
            return Err(RfbParseError);
        }
        loop {
            match self.server_phase {
                ServerPhase::Version => {
                    if self.server_buffer.len() < 12 {
                        return Ok(());
                    }
                    let version: [u8; 12] = self.server_buffer[..12]
                        .try_into()
                        .map_err(|_| RfbParseError)?;
                    if !supported_version(&version) {
                        self.reject();
                        return Err(RfbParseError);
                    }
                    self.server_version = Some(version);
                    self.server_buffer.drain(..12);
                    self.server_phase = ServerPhase::SecurityOffer;
                }
                ServerPhase::SecurityOffer => {
                    if self.server_buffer.is_empty() {
                        return Ok(());
                    }
                    let count = self.server_buffer[0] as usize;
                    if count == 0 {
                        self.reject();
                        return Err(RfbParseError);
                    }
                    if self.server_buffer.len() < count + 1 {
                        return Ok(());
                    }
                    let offered = self.server_buffer[1..=count].to_vec();
                    self.server_buffer.drain(..count + 1);
                    self.offered_security_types = Some(offered);
                    self.server_phase = ServerPhase::AwaitSelection;
                    if !self.server_buffer.is_empty() {
                        self.reject();
                        return Err(RfbParseError);
                    }
                    return Ok(());
                }
                ServerPhase::AwaitSelection => {
                    if !self.server_buffer.is_empty() {
                        self.reject();
                        return Err(RfbParseError);
                    }
                    return Ok(());
                }
                ServerPhase::VncChallenge => {
                    if self.server_buffer.len() < 16 {
                        return Ok(());
                    }
                    self.server_buffer.drain(..16);
                    self.vnc_challenge_received = true;
                    self.server_phase = ServerPhase::SecurityResult;
                }
                ServerPhase::SecurityResult => {
                    if self.server_buffer.len() < 4 {
                        return Ok(());
                    }
                    if self.server_buffer[..4] != [0, 0, 0, 0] {
                        self.reject();
                        return Err(RfbParseError);
                    }
                    self.server_buffer.drain(..4);
                    self.security_result_received = true;
                    self.server_phase = ServerPhase::Complete;
                    self.server_buffer.clear();
                    return Ok(());
                }
                ServerPhase::Complete => return Ok(()),
                ServerPhase::Rejected => return Err(RfbParseError),
            }
        }
    }

    pub fn filter(&mut self, data: &[u8], allow_input: bool) -> Result<Vec<u8>, RfbParseError> {
        if data.is_empty() || self.phase == Phase::Rejected {
            return Err(RfbParseError);
        }
        if self.phase == Phase::Initialized
            && !self.buffer.is_empty()
            && self
                .buffered_authorization
                .is_some_and(|previous| previous != allow_input)
        {
            self.buffer.clear();
            self.buffered_authorization = None;
            return Ok(Vec::new());
        }
        self.buffer.extend_from_slice(data);
        if self.buffer.len() > MAX_RFB_BUFFER_SIZE {
            self.reject();
            return Err(RfbParseError);
        }
        let mut output = Vec::new();
        while self.phase != Phase::Initialized {
            match self.phase {
                Phase::Version => {
                    if self.buffer.len() < 12 {
                        if !b"RFB ".starts_with(&self.buffer[..self.buffer.len().min(4)])
                            && !self.buffer.starts_with(b"RFB ")
                        {
                            self.reject();
                            return Err(RfbParseError);
                        }
                        return Ok(output);
                    }
                    if self.server_version.is_none() {
                        return Ok(output);
                    }
                    let version: [u8; 12] =
                        self.buffer[..12].try_into().map_err(|_| RfbParseError)?;
                    if !supported_version(&version) || self.server_version != Some(version) {
                        self.reject();
                        return Err(RfbParseError);
                    }
                    output.extend_from_slice(&version);
                    self.buffer.drain(..12);
                    self.phase = Phase::SecuritySelection;
                }
                Phase::SecuritySelection => {
                    let Some(offered) = &self.offered_security_types else {
                        return Ok(output);
                    };
                    if self.buffer.is_empty() {
                        return Ok(output);
                    }
                    let selection = self.buffer[0];
                    if !matches!(selection, 1 | 2) || !offered.contains(&selection) {
                        self.reject();
                        return Err(RfbParseError);
                    }
                    self.buffer.remove(0);
                    self.server_phase = if selection == 2 {
                        ServerPhase::VncChallenge
                    } else {
                        ServerPhase::SecurityResult
                    };
                    output.push(selection);
                    self.phase = if selection == 2 {
                        Phase::VncAuthResponse
                    } else {
                        Phase::ClientInit
                    };
                }
                Phase::VncAuthResponse => {
                    if self.buffer.is_empty() {
                        return Ok(output);
                    }
                    if !self.vnc_challenge_received {
                        self.reject();
                        return Err(RfbParseError);
                    }
                    if self.buffer.len() < 16 {
                        return Ok(output);
                    }
                    output.extend_from_slice(&self.buffer[..16]);
                    self.buffer.drain(..16);
                    self.phase = Phase::ClientInit;
                }
                Phase::ClientInit => {
                    if !self.security_result_received {
                        return Ok(output);
                    }
                    if self.buffer.is_empty() {
                        return Ok(output);
                    }
                    let value = self.buffer.remove(0);
                    if value != 1 {
                        self.reject();
                        return Err(RfbParseError);
                    }
                    output.push(value);
                    self.phase = Phase::Initialized;
                }
                Phase::Initialized => break,
                Phase::Rejected => return Err(RfbParseError),
            }
        }
        if !self.buffer.is_empty() && self.buffered_authorization.is_none() {
            self.buffered_authorization = Some(allow_input);
        }
        output.extend(self.filter_initialized(allow_input)?);
        Ok(output)
    }

    fn filter_initialized(&mut self, allow_input: bool) -> Result<Vec<u8>, RfbParseError> {
        let mut offset = 0;
        let mut output = Vec::new();
        while offset < self.buffer.len() {
            let message = &self.buffer[offset..];
            let kind = message[0];
            let length = match kind {
                0 => 20,
                2 => {
                    if message.len() < 4 {
                        break;
                    }
                    4 + 4 * u16::from_be_bytes([message[2], message[3]]) as usize
                }
                3 => 10,
                4 => 8,
                5 => 6,
                6 => {
                    if message.len() < 8 {
                        break;
                    }
                    let text_length =
                        i32::from_be_bytes(message[4..8].try_into().map_err(|_| RfbParseError)?);
                    let length = text_length.unsigned_abs() as usize;
                    if length > MAX_RFB_BUFFER_SIZE - 8 {
                        self.reject();
                        return Err(RfbParseError);
                    }
                    8 + length
                }
                255 => {
                    if message.len() < 2 {
                        break;
                    }
                    if message[1] != 0 {
                        self.reject();
                        return Err(RfbParseError);
                    }
                    12
                }
                _ => {
                    self.reject();
                    return Err(RfbParseError);
                }
            };
            if message.len() < length {
                break;
            }
            if kind == 255 && !matches!(u16::from_be_bytes([message[2], message[3]]), 0 | 1) {
                self.reject();
                return Err(RfbParseError);
            }
            if allow_input || !matches!(kind, 4 | 5 | 6 | 255) {
                output.extend_from_slice(&message[..length]);
            }
            offset += length;
        }
        self.buffer.drain(..offset);
        if self.buffer.is_empty() {
            self.buffered_authorization = None;
        }
        Ok(output)
    }

    fn reject(&mut self) {
        self.buffer.clear();
        self.server_buffer.clear();
        self.buffered_authorization = None;
        self.phase = Phase::Rejected;
        self.server_phase = ServerPhase::Rejected;
    }
}

fn supported_version(version: &[u8; 12]) -> bool {
    version == b"RFB 003.008\n"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn initialized() -> RfbClientParser {
        let mut parser = RfbClientParser::default();
        parser.observe_server(b"RFB 003.008\n").unwrap();
        assert_eq!(
            parser.filter(b"RFB 003.008\n", false).unwrap(),
            b"RFB 003.008\n"
        );
        parser.observe_server(b"\x01\x01").unwrap();
        assert_eq!(parser.filter(b"\x01", false).unwrap(), b"\x01");
        parser.observe_server(b"\0\0\0\0").unwrap();
        assert_eq!(parser.filter(b"\x01", false).unwrap(), b"\x01");
        parser
    }

    #[test]
    fn matching_server_version_and_offered_security_type_are_forwarded() {
        assert_eq!(
            initialized().filter(&[2, 0, 0, 0], false).unwrap(),
            &[2, 0, 0, 0]
        );
    }

    #[test]
    fn client_init_requires_shared_mode() {
        let mut exclusive = ready_for_client_init();
        assert!(exclusive.filter(&[0], false).is_err());

        let mut shared = ready_for_client_init();
        assert_eq!(shared.filter(&[1], false).unwrap(), [1]);
    }

    fn ready_for_client_init() -> RfbClientParser {
        let mut parser = RfbClientParser::default();
        parser.observe_server(b"RFB 003.008\n").unwrap();
        parser.filter(b"RFB 003.008\n", false).unwrap();
        parser.observe_server(b"\x01\x01").unwrap();
        parser.filter(b"\x01", false).unwrap();
        parser.observe_server(b"\0\0\0\0").unwrap();
        parser
    }

    #[test]
    fn mismatched_version_unoffered_selection_and_unsupported_type_fail_closed() {
        let mut version_mismatch = RfbClientParser::default();
        version_mismatch.observe_server(b"RFB 003.008\n").unwrap();
        assert!(version_mismatch.filter(b"RFB 003.007\n", false).is_err());

        let mut unoffered = RfbClientParser::default();
        unoffered.observe_server(b"RFB 003.008\n").unwrap();
        unoffered.filter(b"RFB 003.008\n", false).unwrap();
        unoffered.observe_server(b"\x01\x01").unwrap();
        assert!(unoffered.filter(b"\x02", false).is_err());

        let mut unsupported = RfbClientParser::default();
        unsupported.observe_server(b"RFB 003.008\n").unwrap();
        unsupported.filter(b"RFB 003.008\n", false).unwrap();
        unsupported.observe_server(b"\x01\x13").unwrap();
        assert!(unsupported.filter(b"\x13", false).is_err());
    }

    #[test]
    fn vnc_auth_is_forwarded_only_after_upstream_challenge() {
        let mut parser = RfbClientParser::default();
        parser.observe_server(b"RFB 003.008\n").unwrap();
        parser.filter(b"RFB 003.008\n", false).unwrap();
        parser.observe_server(b"\x01\x02").unwrap();
        assert_eq!(parser.filter(b"\x02", false).unwrap(), b"\x02");
        parser.observe_server(&[7; 16]).unwrap();
        assert_eq!(parser.filter(&[9; 16], false).unwrap(), &[9; 16]);
        parser.observe_server(b"\0\0\0\0").unwrap();
        assert_eq!(parser.filter(b"\x01", false).unwrap(), b"\x01");
    }

    #[test]
    fn client_auth_response_before_server_challenge_fails_closed() {
        let mut parser = RfbClientParser::default();
        parser.observe_server(b"RFB 003.008\n").unwrap();
        parser.filter(b"RFB 003.008\n", false).unwrap();
        parser.observe_server(b"\x01\x02").unwrap();
        parser.filter(b"\x02", false).unwrap();
        assert!(parser.filter(&[9; 16], false).is_err());
    }

    #[test]
    fn input_requires_active_owner_lease() {
        let key = [4, 1, 0, 0, 0, 0, 0, 0];
        let owner = "viewer@example.test";
        let active = viewer_input_authorized(owner, true, Some(owner));
        assert!(initialized().filter(&key, false).unwrap().is_empty());
        assert_eq!(initialized().filter(&key, active).unwrap(), key);
        assert!(!viewer_input_authorized(owner, false, Some(owner)));
        assert!(!viewer_input_authorized(owner, true, None));
        assert!(!viewer_input_authorized(
            owner,
            true,
            Some("other@example.test")
        ));
    }

    #[test]
    fn authorization_change_discards_incomplete_input_frame() {
        let event = [255, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0];
        let mut parser = initialized();
        assert!(parser.filter(&event[..5], false).unwrap().is_empty());
        assert!(parser.filter(&event[5..], true).unwrap().is_empty());
    }

    #[test]
    fn malformed_frames_and_unknown_types_fail_closed() {
        for frame in [
            &[255, 1][..],
            &[99][..],
            &[255, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0][..],
        ] {
            assert!(initialized().filter(frame, true).is_err());
        }
    }

    #[test]
    fn qemu_extended_key_events_are_lease_gated() {
        let event = [255, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0];
        assert!(initialized().filter(&event, false).unwrap().is_empty());
        assert_eq!(initialized().filter(&event, true).unwrap(), event);
    }
}
