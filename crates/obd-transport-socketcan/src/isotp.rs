//! Pure-Rust ISO 15765-2 (ISO-TP) framing over raw CAN 2.0B frames.
//!
//! Supports standard 11-bit IDs, 29-bit extended CAN IDs, optional ISO-TP extended
//! addressing (`N_TA` / `N_SA`), single-frame and multi-frame TX/RX with Flow Control,
//! UDS NRC `0x78` (`ResponsePending`) deadline extensions, and stale response filtering.

use std::thread;
use std::time::{Duration, Instant};

use obd_types::{IsoTpRequest, IsoTpResponse, ObdError, RawCanFrame, Result};

/// Standard OBD/ISO-TP padding byte (matching SAE J2534 / OEM diagnostic conventions).
pub const CAN_PAD_BYTE: u8 = 0xCC;

/// 8-byte classic CAN frame representation independent of OS socket structures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CanFrame {
    pub can_id: u32,
    pub extended: bool,
    pub len: u8,
    pub data: [u8; 8],
}

impl CanFrame {
    /// Construct a padded 8-byte ISO-TP CAN frame.
    pub fn padded_isotp(can_id: u32, extended: bool, payload: &[u8]) -> Self {
        let mut data = [CAN_PAD_BYTE; 8];
        for (dst, &src) in data.iter_mut().zip(payload.iter()) {
            *dst = src;
        }
        Self {
            can_id: if extended {
                can_id & 0x1FFF_FFFF
            } else {
                can_id & 0x7FF
            },
            extended,
            len: 8,
            data,
        }
    }

    /// Construct a raw CAN frame preserving exact DLC (0..=8).
    pub fn raw(can_id: u32, extended: bool, payload: &[u8]) -> Self {
        let mut data = [0u8; 8];
        let mut copy_len = 0u8;
        for (dst, &src) in data.iter_mut().zip(payload.iter()) {
            *dst = src;
            copy_len = copy_len.saturating_add(1);
        }
        Self {
            can_id: if extended {
                can_id & 0x1FFF_FFFF
            } else {
                can_id & 0x7FF
            },
            extended,
            len: copy_len,
            data,
        }
    }

    pub fn payload(&self) -> &[u8] {
        let n = usize::from(self.len).min(self.data.len());
        self.data.get(..n).unwrap_or(&self.data)
    }
}

/// Abstract CAN socket operations so ISO-TP state machine is 100% testable without kernel sockets.
pub trait CanBusIo {
    fn drain_rx(&mut self);
    fn send_frame(&mut self, frame: &CanFrame) -> Result<()>;
    fn recv_frame(&mut self, deadline: Instant) -> Result<Option<CanFrame>>;
}

fn recv_matching<IO: CanBusIo>(
    io: &mut IO,
    expected_id: u32,
    expected_extended: bool,
    expected_source_addr: Option<u8>,
    deadline: Instant,
) -> Result<Option<Vec<u8>>> {
    loop {
        if Instant::now() >= deadline {
            return Ok(None);
        }
        let Some(frame) = io.recv_frame(deadline)? else {
            return Ok(None);
        };
        if frame.can_id != expected_id || frame.extended != expected_extended {
            continue;
        }
        let bytes = frame.payload();
        if let Some(sa) = expected_source_addr {
            let [first, rest @ ..] = bytes else {
                continue;
            };
            if *first != sa || rest.is_empty() {
                continue;
            }
            return Ok(Some(rest.to_vec()));
        }
        if bytes.is_empty() {
            continue;
        }
        return Ok(Some(bytes.to_vec()));
    }
}

fn build_isotp_frame(
    can_id: u32,
    extended: bool,
    target_addr: Option<u8>,
    pci_and_data: &[u8],
) -> CanFrame {
    let mut buf = Vec::with_capacity(8);
    if let Some(ta) = target_addr {
        buf.push(ta);
    }
    buf.extend_from_slice(pci_and_data);
    CanFrame::padded_isotp(can_id, extended, &buf)
}

fn send_isotp_request<IO: CanBusIo>(
    io: &mut IO,
    request: &IsoTpRequest,
    deadline: Instant,
) -> Result<()> {
    let payload = &request.payload;
    if payload.is_empty() || payload.len() > 4095 {
        return Err(ObdError::InvalidArgument(format!(
            "ISO-TP payload length {} is out of range (1..=4095).",
            payload.len()
        )));
    }

    let addr_overhead = usize::from(request.target_address.is_some());
    let sf_max = 7 - addr_overhead;
    let ff_data_len = 6 - addr_overhead;
    let cf_data_len = 7 - addr_overhead;

    if payload.len() <= sf_max {
        let mut pci = Vec::with_capacity(1 + payload.len());
        pci.push(payload.len() as u8);
        pci.extend_from_slice(payload);
        let frame = build_isotp_frame(
            request.tx_id,
            request.extended_addressing,
            request.target_address,
            &pci,
        );
        return io.send_frame(&frame);
    }

    // Multi-frame TX: First Frame (FF) -> await Flow Control (FC) -> Consecutive Frames (CF)
    let total_len = payload.len();
    let ff_slice = payload.get(..ff_data_len).ok_or_else(|| {
        ObdError::InvalidArgument("ISO-TP payload shorter than first-frame chunk.".into())
    })?;
    let mut ff = Vec::with_capacity(2 + ff_data_len);
    ff.push(0x10 | (((total_len >> 8) & 0x0F) as u8));
    ff.push((total_len & 0xFF) as u8);
    ff.extend_from_slice(ff_slice);
    io.send_frame(&build_isotp_frame(
        request.tx_id,
        request.extended_addressing,
        request.target_address,
        &ff,
    ))?;

    let mut offset = ff_data_len;
    let mut seq: u8 = 1;
    let mut block_remaining: Option<u8> = None;
    let mut st_min_ms: u64 = 0;

    while offset < total_len {
        if block_remaining.is_none() || block_remaining == Some(0) {
            loop {
                let fc = recv_matching(
                    io,
                    request.rx_id,
                    request.extended_addressing,
                    request.source_address,
                    deadline,
                )?
                .ok_or_else(|| {
                    ObdError::ProtocolTimeout(
                        "No ISO-TP flow-control frame received from ECU.".into(),
                    )
                })?;
                let Some(&fc0) = fc.first() else {
                    return Err(ObdError::ProtocolTimeout(
                        "Received empty ISO-TP Flow Control frame.".into(),
                    ));
                };
                if (fc0 & 0xF0) != 0x30 {
                    return Err(ObdError::ProtocolTimeout(format!(
                        "Expected ISO-TP Flow Control (0x3x), got 0x{fc0:02X}."
                    )));
                }
                let flow_status = fc0 & 0x0F;
                match flow_status {
                    0x00 => {
                        // Clear To Send
                        let bs = fc.get(1).copied().unwrap_or(0);
                        block_remaining = if bs == 0 { None } else { Some(bs) };
                        let st = fc.get(2).copied().unwrap_or(0);
                        // ISO 15765-2: 0x00..=0x7F = ms, 0xF1..=0xF9 = 100..900 us (-> 1 ms), reserved -> 127 ms
                        st_min_ms = if st <= 0x7F {
                            u64::from(st)
                        } else if (0xF1..=0xF9).contains(&st) {
                            1
                        } else {
                            127
                        };
                        break;
                    }
                    0x01 => {
                        // Wait: continue polling for CTS until deadline
                    }
                    0x02 => {
                        return Err(ObdError::ProtocolTimeout(
                            "ECU reported ISO-TP Flow Control overflow (0x32).".into(),
                        ));
                    }
                    other => {
                        return Err(ObdError::ProtocolTimeout(format!(
                            "Invalid ISO-TP Flow Control status 0x{other:X}."
                        )));
                    }
                }
            }
        }

        let end = offset.saturating_add(cf_data_len).min(total_len);
        let chunk = payload.get(offset..end).unwrap_or(&[]);
        let mut cf = Vec::with_capacity(1 + chunk.len());
        cf.push(0x20 | (seq & 0x0F));
        cf.extend_from_slice(chunk);
        io.send_frame(&build_isotp_frame(
            request.tx_id,
            request.extended_addressing,
            request.target_address,
            &cf,
        ))?;

        offset = end;
        seq = (seq + 1) & 0x0F;
        if let Some(rem) = block_remaining.as_mut() {
            *rem = rem.saturating_sub(1);
        }
        if st_min_ms > 0 && offset < total_len {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err(ObdError::ProtocolTimeout(
                    "ISO-TP multi-frame TX timed out during STmin delay.".into(),
                ));
            }
            thread::sleep(Duration::from_millis(st_min_ms).min(rem));
        }
    }

    Ok(())
}

fn receive_one_isotp_pdu<IO: CanBusIo>(
    io: &mut IO,
    request: &IsoTpRequest,
    deadline: Instant,
) -> Result<Option<Vec<u8>>> {
    let min_mf_len = if request.source_address.is_some() {
        7
    } else {
        8
    };
    loop {
        let Some(first) = recv_matching(
            io,
            request.rx_id,
            request.extended_addressing,
            request.source_address,
            deadline,
        )?
        else {
            return Ok(None);
        };

        let Some(&pci0) = first.first() else {
            continue;
        };
        let pci_type = (pci0 & 0xF0) >> 4;
        match pci_type {
            0x0 => {
                let length = usize::from(pci0 & 0x0F);
                let Some(sf_data) = (length > 0).then(|| first.get(1..=length)).flatten() else {
                    return Err(ObdError::ProtocolTimeout(format!(
                        "Malformed ISO-TP single frame (length={length}, frame_len={}).",
                        first.len()
                    )));
                };
                return Ok(Some(sf_data.to_vec()));
            }
            0x1 => {
                let [b0, b1, ff_rest @ ..] = first.as_slice() else {
                    return Err(ObdError::ProtocolTimeout(
                        "Truncated ISO-TP First Frame received.".into(),
                    ));
                };
                let total_len = (usize::from(*b0 & 0x0F) << 8) | usize::from(*b1);
                if total_len < min_mf_len || total_len > 4095 || ff_rest.is_empty() {
                    return Err(ObdError::ProtocolTimeout(format!(
                        "Invalid ISO-TP multi-frame length {total_len}."
                    )));
                }
                let mut assembled = Vec::with_capacity(total_len);
                assembled.extend_from_slice(ff_rest);

                // Send Flow Control: CTS (0x30), BlockSize=0 (unlimited), STmin=0
                let fc = build_isotp_frame(
                    request.tx_id,
                    request.extended_addressing,
                    request.target_address,
                    &[0x30, 0x00, 0x00],
                );
                io.send_frame(&fc)?;

                let mut expected_seq: u8 = 1;
                while assembled.len() < total_len {
                    let cf = recv_matching(
                        io,
                        request.rx_id,
                        request.extended_addressing,
                        request.source_address,
                        deadline,
                    )?
                    .ok_or_else(|| {
                        ObdError::ProtocolTimeout(
                            "ISO-TP multi-frame reception aborted (timeout).".into(),
                        )
                    })?;
                    let [cf0, cf_rest @ ..] = cf.as_slice() else {
                        return Err(ObdError::ProtocolTimeout(
                            "Empty ISO-TP consecutive frame received.".into(),
                        ));
                    };
                    if ((*cf0 & 0xF0) >> 4) != 0x2 || (*cf0 & 0x0F) != expected_seq {
                        return Err(ObdError::ProtocolTimeout(format!(
                            "Invalid ISO-TP sequence number received (expected {expected_seq}, got 0x{cf0:02X})."
                        )));
                    }
                    assembled.extend_from_slice(cf_rest);
                    expected_seq = (expected_seq + 1) & 0x0F;
                }
                assembled.truncate(total_len);
                return Ok(Some(assembled));
            }
            // Ignore stray Consecutive/Flow-Control frames while awaiting SF/FF
            0x2 | 0x3 => {}
            _ => {
                return Err(ObdError::ProtocolTimeout(format!(
                    "Unexpected ISO-TP PCI type: 0x{pci0:02X}"
                )));
            }
        }
    }
}

/// Execute a full ISO-TP request/response transaction over `CanBusIo`.
pub fn execute_isotp_transaction<IO: CanBusIo>(
    io: &mut IO,
    request: &IsoTpRequest,
) -> Result<IsoTpResponse> {
    let Some(&req_sid) = request.payload.first() else {
        return Err(ObdError::InvalidArgument(
            "ISO-TP request payload cannot be empty.".into(),
        ));
    };
    io.drain_rx();
    let start = Instant::now();
    let base_timeout = Duration::from_millis(u64::from(request.timeout_ms.max(10)));
    let mut deadline = start + base_timeout;
    let max_deadline = start + base_timeout.max(Duration::from_secs(10));

    send_isotp_request(io, request, deadline)?;

    while Instant::now() < deadline {
        let Some(resp_payload) = receive_one_isotp_pdu(io, request, deadline)? else {
            break;
        };

        // Handle UDS NRC 0x78 (ResponsePending): extend deadline (capped at `max_deadline`).
        if let [0x7F, rej_sid, 0x78, ..] = resp_payload.as_slice()
            && *rej_sid == req_sid
        {
            let extended_deadline = (Instant::now() + Duration::from_secs(2)).min(max_deadline);
            if extended_deadline > deadline {
                deadline = extended_deadline;
            }
            continue;
        }

        // Filter stale responses whose service ID doesn't match the current request.
        let Some(&resp_sid) = resp_payload.first() else {
            continue;
        };
        if resp_sid == 0x7F {
            if resp_payload.get(1).copied() != Some(req_sid) {
                continue;
            }
        } else if resp_sid != req_sid.wrapping_add(0x40) {
            continue;
        }
        if req_sid == 0x22
            && let [0x22, req_hi, req_lo] = request.payload.as_slice()
            && let [0x62, resp_hi, resp_lo, ..] = resp_payload.as_slice()
            && (*resp_hi != *req_hi || *resp_lo != *req_lo)
        {
            continue;
        }

        let latency_ms = (start.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
        return Ok(IsoTpResponse {
            rx_id: request.rx_id,
            payload: resp_payload,
            latency_ms,
        });
    }

    Err(ObdError::NoVehicleResponse(format!(
        "No CAN response from 0x{:X} on '{}' within {} ms.",
        request.rx_id, request.bus, request.timeout_ms
    )))
}

/// Execute a raw CAN frame exchange over `CanBusIo` (for Phase 5 OEM legacy protocols).
pub fn execute_raw_can_transaction<IO: CanBusIo>(
    io: &mut IO,
    frame: &RawCanFrame,
    rx_id: u32,
    timeout_ms: u32,
) -> Result<Vec<RawCanFrame>> {
    io.drain_rx();
    let deadline = Instant::now() + Duration::from_millis(u64::from(timeout_ms.max(10)));
    let tx = CanFrame::raw(frame.can_id, frame.extended, &frame.data);
    io.send_frame(&tx)?;

    let mut responses = Vec::new();
    while Instant::now() < deadline {
        let Some(rx) = io.recv_frame(deadline)? else {
            break;
        };
        if rx.can_id == rx_id {
            responses.push(RawCanFrame {
                bus: frame.bus.clone(),
                can_id: rx.can_id,
                extended: rx.extended,
                data: rx.payload().to_vec(),
            });
            break;
        }
    }

    if responses.is_empty() {
        return Err(ObdError::NoVehicleResponse(format!(
            "No raw CAN response from 0x{rx_id:X} on '{}' within {timeout_ms} ms.",
            frame.bus
        )));
    }
    Ok(responses)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use std::collections::VecDeque;

    use super::*;

    struct FakeBus {
        tx_log: Vec<CanFrame>,
        rx_queue: VecDeque<CanFrame>,
    }

    impl FakeBus {
        fn with_rx(frames: Vec<CanFrame>) -> Self {
            Self {
                tx_log: Vec::new(),
                rx_queue: VecDeque::from(frames),
            }
        }
    }

    impl CanBusIo for FakeBus {
        fn drain_rx(&mut self) {}

        fn send_frame(&mut self, frame: &CanFrame) -> Result<()> {
            self.tx_log.push(*frame);
            Ok(())
        }

        fn recv_frame(&mut self, _deadline: Instant) -> Result<Option<CanFrame>> {
            Ok(self.rx_queue.pop_front())
        }
    }

    #[test]
    fn single_frame_obd2_roundtrip() {
        let mut bus = FakeBus::with_rx(vec![CanFrame::padded_isotp(
            0x7E8,
            false,
            &[0x04, 0x41, 0x0C, 0x0C, 0xD0],
        )]);
        let req = IsoTpRequest::new("hs_can", 0x7E0, 0x7E8, vec![0x01, 0x0C]);
        let resp = execute_isotp_transaction(&mut bus, &req).expect("SF roundtrip");
        assert_eq!(resp.rx_id, 0x7E8);
        assert_eq!(resp.payload, vec![0x41, 0x0C, 0x0C, 0xD0]);
        assert_eq!(bus.tx_log.len(), 1);
        assert_eq!(&bus.tx_log[0].data[..3], &[0x02, 0x01, 0x0C]);
        assert_eq!(bus.tx_log[0].data[7], CAN_PAD_BYTE);
    }

    #[test]
    fn multiframe_rx_and_nrc78_pending() {
        // First respond with NRC 0x78 (ResponsePending), then a 17-byte VIN over FF + 2 CFs
        let vin = b"YV1BW714081000001";
        let mut full_pdu = vec![0x62, 0xF1, 0x90];
        full_pdu.extend_from_slice(vin);
        assert_eq!(full_pdu.len(), 20);

        let ff = CanFrame::padded_isotp(
            0x7E8,
            false,
            &[
                0x10,
                20,
                full_pdu[0],
                full_pdu[1],
                full_pdu[2],
                full_pdu[3],
                full_pdu[4],
                full_pdu[5],
            ],
        );
        let cf1 = CanFrame::padded_isotp(
            0x7E8,
            false,
            &[
                0x21,
                full_pdu[6],
                full_pdu[7],
                full_pdu[8],
                full_pdu[9],
                full_pdu[10],
                full_pdu[11],
                full_pdu[12],
            ],
        );
        let cf2 = CanFrame::padded_isotp(
            0x7E8,
            false,
            &[
                0x22,
                full_pdu[13],
                full_pdu[14],
                full_pdu[15],
                full_pdu[16],
                full_pdu[17],
                full_pdu[18],
                full_pdu[19],
            ],
        );
        let pending = CanFrame::padded_isotp(0x7E8, false, &[0x03, 0x7F, 0x22, 0x78]);

        let mut bus = FakeBus::with_rx(vec![pending, ff, cf1, cf2]);
        let req = IsoTpRequest::new("hs_can", 0x7E0, 0x7E8, vec![0x22, 0xF1, 0x90]);
        let resp = execute_isotp_transaction(&mut bus, &req).expect("MF RX + NRC 78");
        assert_eq!(resp.payload, full_pdu);
        // TX should have sent the request + 1 Flow Control frame
        assert_eq!(bus.tx_log.len(), 2);
        assert_eq!(&bus.tx_log[1].data[..3], &[0x30, 0x00, 0x00]);
    }

    #[test]
    fn multiframe_tx_with_flow_control() {
        let fc = CanFrame::padded_isotp(0x7E8, false, &[0x30, 0x00, 0x00]);
        let ack = CanFrame::padded_isotp(0x7E8, false, &[0x04, 0x71, 0x01, 0xF0, 0x01]);
        let mut bus = FakeBus::with_rx(vec![fc, ack]);

        let payload = vec![0x31, 0x01, 0xF0, 0x01, 0x11, 0x22, 0x33, 0x44, 0x55];
        let req = IsoTpRequest::new("hs_can", 0x7E0, 0x7E8, payload);
        let resp = execute_isotp_transaction(&mut bus, &req).expect("MF TX");
        assert_eq!(resp.payload, vec![0x71, 0x01, 0xF0, 0x01]);
        assert_eq!(bus.tx_log.len(), 2); // FF + 1 CF
        assert_eq!(bus.tx_log[0].data[0], 0x10);
        assert_eq!(bus.tx_log[0].data[1], 9);
        assert_eq!(bus.tx_log[1].data[0], 0x21);
    }

    #[test]
    fn extended_addressing_and_29bit_can() {
        // BMW F30 gateway style: N_TA=0x12 on TX, N_SA=0xF1 on RX, 29-bit CAN ID
        let rx_frame = CanFrame::padded_isotp(0x18DA_F112, true, &[0xF1, 0x02, 0x7E, 0x00]);
        let mut bus = FakeBus::with_rx(vec![rx_frame]);
        let mut req = IsoTpRequest::new("hs_can", 0x18DA_12F1, 0x18DA_F112, vec![0x3E, 0x00]);
        req.extended_addressing = true;
        req.target_address = Some(0x12);
        req.source_address = Some(0xF1);

        let resp = execute_isotp_transaction(&mut bus, &req).expect("extended addressing");
        assert_eq!(resp.payload, vec![0x7E, 0x00]);
        assert!(bus.tx_log[0].extended);
        assert_eq!(bus.tx_log[0].can_id, 0x18DA_12F1);
        assert_eq!(&bus.tx_log[0].data[..4], &[0x12, 0x02, 0x3E, 0x00]);
    }

    #[test]
    fn raw_can_roundtrip() {
        let mut bus = FakeBus::with_rx(vec![CanFrame::raw(0x0080_0003, true, &[0xCD, 0x7A, 0xA6])]);
        let tx = RawCanFrame {
            bus: "hs_can".into(),
            can_id: 0x000F_FFFE,
            extended: true,
            data: vec![0xCB, 0x7A, 0xA6, 0x00, 0x00, 0x00, 0x00, 0x00],
        };
        let frames = execute_raw_can_transaction(&mut bus, &tx, 0x0080_0003, 500).expect("raw CAN");
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].data, vec![0xCD, 0x7A, 0xA6]);
    }
}
