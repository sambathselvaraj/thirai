use std::sync::{Arc, Mutex};

use bytes::Bytes;
use tokio::sync::broadcast;

/// MPEG-TS packet size in bytes.
pub const TS_PACKET_SIZE: usize = 188;
const TS_SYNC_BYTE: u8 = 0x47;
const PAT_PID: u16 = 0x0000;
const MAX_GOP_CACHE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Default)]
struct GopState {
    /// Remainder bytes if an incoming appsink buffer wasn't aligned to 188 bytes.
    pending: Vec<u8>,
    /// Most recent PAT packet (188 bytes).
    last_pat: Option<[u8; TS_PACKET_SIZE]>,
    /// Known PMT PID extracted from the latest PAT.
    pmt_pid: Option<u16>,
    /// Most recent PMT packet (188 bytes).
    last_pmt: Option<[u8; TS_PACKET_SIZE]>,
    /// Cached packets from the latest keyframe / PAT+PMT boundary onward.
    gop_cache: Vec<u8>,
}

/// Fan-out hub for live MPEG-TS streams with a keyframe-aligned GOP cache.
///
/// New HTTP clients receive the cached PAT + PMT + latest GOP bytes immediately so decoders
/// synchronize cleanly without waiting up to a full keyframe interval.
#[derive(Clone)]
pub struct TsHub {
    tx: broadcast::Sender<Bytes>,
    state: Arc<Mutex<GopState>>,
}

pub struct TsSubscription {
    pub initial_gop: Bytes,
    pub rx: broadcast::Receiver<Bytes>,
}

impl Default for TsHub {
    fn default() -> Self {
        Self::new(256)
    }
}

impl TsHub {
    pub fn new(channel_capacity: usize) -> Self {
        let (tx, _) = broadcast::channel(channel_capacity);
        Self {
            tx,
            state: Arc::new(Mutex::new(GopState::default())),
        }
    }

    /// Pushes raw MPEG-TS bytes from `mpegtsmux` into the GOP cache and live subscribers.
    pub fn push_chunk(&self, chunk: &[u8]) {
        if chunk.is_empty() {
            return;
        }
        {
            let mut st = self.state.lock().expect("ts_hub mutex poisoned");
            st.pending.extend_from_slice(chunk);

            // Re-sync to 0x47 if necessary.
            while st.pending.len() >= TS_PACKET_SIZE {
                if st.pending[0] != TS_SYNC_BYTE {
                    if let Some(pos) = st.pending.iter().position(|&b| b == TS_SYNC_BYTE) {
                        st.pending.drain(..pos);
                    } else {
                        st.pending.clear();
                        break;
                    }
                    if st.pending.len() < TS_PACKET_SIZE {
                        break;
                    }
                }

                let mut pkt = [0u8; TS_PACKET_SIZE];
                pkt.copy_from_slice(&st.pending[..TS_PACKET_SIZE]);
                st.pending.drain(..TS_PACKET_SIZE);

                let pid = ts_pid(&pkt);
                let pusi = (pkt[1] & 0x40) != 0;
                let has_adaptation = (pkt[3] & 0x20) != 0;
                let random_access = has_adaptation && pkt[4] > 0 && (pkt[5] & 0x40) != 0;

                if pid == PAT_PID && pusi {
                    st.last_pat = Some(pkt);
                    if let Some(pmt) = parse_pat_pmt_pid(&pkt) {
                        st.pmt_pid = Some(pmt);
                    }
                } else if st.pmt_pid == Some(pid) && pusi {
                    st.last_pmt = Some(pkt);
                }

                if random_access {
                    st.gop_cache.clear();
                    if let Some(pat) = st.last_pat {
                        st.gop_cache.extend_from_slice(&pat);
                    }
                    if let Some(pmt) = st.last_pmt {
                        st.gop_cache.extend_from_slice(&pmt);
                    }
                }

                if st.gop_cache.len() + TS_PACKET_SIZE <= MAX_GOP_CACHE_BYTES {
                    st.gop_cache.extend_from_slice(&pkt);
                }
            }
        }

        let _ = self.tx.send(Bytes::copy_from_slice(chunk));
    }

    pub fn subscribe(&self) -> TsSubscription {
        let initial = {
            let st = self.state.lock().expect("ts_hub mutex poisoned");
            Bytes::copy_from_slice(&st.gop_cache)
        };
        TsSubscription {
            initial_gop: initial,
            rx: self.tx.subscribe(),
        }
    }

    pub fn subscriber_count(&self) -> usize {
        self.tx.receiver_count()
    }
}

fn ts_pid(pkt: &[u8; TS_PACKET_SIZE]) -> u16 {
    u16::from_be_bytes([pkt[1] & 0x1f, pkt[2]])
}

/// Extracts the first program's PMT PID from a standard single-program PAT TS packet.
fn parse_pat_pmt_pid(pkt: &[u8; TS_PACKET_SIZE]) -> Option<u16> {
    let afc = (pkt[3] >> 4) & 0x03;
    let mut offset = 4usize;
    if afc == 2 || afc == 3 {
        let len = *pkt.get(offset)? as usize;
        offset = offset.checked_add(1 + len)?;
    }
    let pointer = *pkt.get(offset)? as usize;
    offset = offset.checked_add(1 + pointer)?;
    // table_id (1) + flags/len (2) + tsid (2) + ver/cur (1) + sec (1) + last_sec (1) = 8 bytes
    let prog_offset = offset.checked_add(8)?;
    if prog_offset + 4 > TS_PACKET_SIZE {
        return None;
    }
    // Skip NIT (program_number == 0) if present; inspect first 2 entries.
    for entry in 0..2 {
        let pos = prog_offset + entry * 4;
        if pos + 4 > TS_PACKET_SIZE {
            break;
        }
        let prog_num = u16::from_be_bytes([pkt[pos], pkt[pos + 1]]);
        let pmt_pid = u16::from_be_bytes([pkt[pos + 2] & 0x1f, pkt[pos + 3]]);
        if prog_num != 0 && pmt_pid != 0 {
            return Some(pmt_pid);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_ts_packet(pid: u16, pusi: bool, random_access: bool, payload: &[u8]) -> [u8; 188] {
        let mut pkt = [0xffu8; 188];
        pkt[0] = 0x47;
        pkt[1] = ((pid >> 8) as u8 & 0x1f) | if pusi { 0x40 } else { 0 };
        pkt[2] = (pid & 0xff) as u8;
        if random_access {
            pkt[3] = 0x30; // adaptation + payload
            pkt[4] = 1; // adaptation length
            pkt[5] = 0x40; // random_access_indicator
            let copy_len = payload.len().min(182);
            pkt[6..6 + copy_len].copy_from_slice(&payload[..copy_len]);
        } else {
            pkt[3] = 0x10; // payload only
            let copy_len = payload.len().min(184);
            pkt[4..4 + copy_len].copy_from_slice(&payload[..copy_len]);
        }
        pkt
    }

    #[test]
    fn gop_cache_resets_on_random_access_and_prepends_pat_pmt() {
        let hub = TsHub::new(16);

        // Minimal PAT pointing program 1 -> PMT PID 0x1000
        let mut pat_payload = [0u8; 16];
        pat_payload[0] = 0; // pointer
        pat_payload[1] = 0x00; // table_id
        pat_payload[9] = 0x00;
        pat_payload[10] = 0x01; // program 1
        pat_payload[11] = 0xe0 | 0x10;
        pat_payload[12] = 0x00; // PMT PID 0x1000
        let pat = make_ts_packet(0x0000, true, false, &pat_payload);
        let pmt = make_ts_packet(0x1000, true, false, &[0x02]);
        let old_video = make_ts_packet(0x0100, false, false, &[1, 2, 3]);
        let idr_video = make_ts_packet(0x0100, true, true, &[9, 9, 9]);

        hub.push_chunk(&pat);
        hub.push_chunk(&pmt);
        hub.push_chunk(&old_video);
        hub.push_chunk(&idr_video);

        let sub = hub.subscribe();
        // Should contain PAT + PMT + IDR (3 packets = 564 bytes)
        assert_eq!(sub.initial_gop.len(), 3 * 188);
        assert_eq!(&sub.initial_gop[0..188], &pat);
        assert_eq!(&sub.initial_gop[188..376], &pmt);
        assert_eq!(&sub.initial_gop[376..564], &idr_video);
    }
}
