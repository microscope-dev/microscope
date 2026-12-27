//! Host-independent, zero-unsafe wire codec for Darwin Mach IPC
//! exception messages (MIG IDs 2405/2505 and 2407/2507) and preload handoffs.
//!
//! Compiled, unit-tested, Miri-tested, and fuzzed on both Linux and macOS.

use crate::arch::aarch64::Registers;

pub const MACH_MSG_HEADER_SIZE: usize = 24;
pub const MACH_MSG_BODY_SIZE: usize = 4;
pub const MACH_MSG_PORT_DESC_SIZE: usize = 12;

pub const MACH_MSGH_BITS_COMPLEX: u32 = 0x8000_0000;
pub const MACH_MSG_TYPE_MOVE_SEND_ONCE: u32 = 18;
pub const MACH_MSG_TYPE_COPY_SEND: u32 = 19;
pub const MACH_MSG_TYPE_MAKE_SEND: u32 = 20;
pub const MACH_MSG_PORT_DESCRIPTOR: u8 = 0;

pub const EXC_BAD_ACCESS: i32 = 1;
pub const EXC_BAD_INSTRUCTION: i32 = 2;
pub const EXC_ARITHMETIC: i32 = 3;
pub const EXC_SOFTWARE: i32 = 5;
pub const EXC_BREAKPOINT: i32 = 6;
pub const EXC_CRASH: i32 = 10;

pub const EXC_SOFT_SIGNAL: i64 = 0x10003;
pub const EXC_ARM_BREAKPOINT: i64 = 1;
pub const EXC_ARM_DA_DEBUG: i64 = 0x102;

pub const EXCEPTION_DEFAULT: u32 = 1;
pub const EXCEPTION_STATE_IDENTITY: u32 = 3;
pub const MACH_EXCEPTION_CODES: u32 = 0x8000_0000;

pub const ARM_THREAD_STATE64_FLAVOR: i32 = 6;
pub const ARM_THREAD_STATE64_COUNT: u32 = 68;
pub const ARM_THREAD_STATE64_BYTES: usize = 272;

/// MIG request/reply IDs for `mach_exception_raise` (`EXCEPTION_DEFAULT | MACH_EXCEPTION_CODES`).
pub const MSG_ID_EXCEPTION_RAISE: i32 = 2405;
pub const MSG_ID_EXCEPTION_RAISE_REPLY: i32 = 2505;

/// MIG request/reply IDs for `mach_exception_raise_state_identity`
/// (`EXCEPTION_STATE_IDENTITY | MACH_EXCEPTION_CODES`).
pub const MSG_ID_EXCEPTION_RAISE_STATE_IDENTITY: i32 = 2407;
pub const MSG_ID_EXCEPTION_RAISE_STATE_IDENTITY_REPLY: i32 = 2507;

/// Custom Mach message IDs for `libmicroscope_preload.dylib` task-port handoff.
pub const MSG_ID_PRELOAD_HANDOFF: i32 = 0x4d53_0001;
pub const MSG_ID_PRELOAD_GO_AHEAD: i32 = 0x4d53_0002;
pub const MSG_ID_PRELOAD_GO_AHEAD_STOP: i32 = 0x4d53_0003;
pub const MSG_ID_PRELOAD_FORK_HANDOFF: i32 = 0x4d53_0004;

/// Default little-endian `NDR_record` verified against Apple SDK 14.4 (`<mach/ndr.h>`).
pub const NDR_RECORD: [u8; 8] = [0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00];

pub const REPLY_2505_SIZE: usize = 36;
pub const REPLY_2507_SIZE: usize = 44 + ARM_THREAD_STATE64_BYTES;
pub const PRELOAD_HANDOFF_SIZE: usize =
    MACH_MSG_HEADER_SIZE + MACH_MSG_BODY_SIZE + MACH_MSG_PORT_DESC_SIZE + 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireError {
    Truncated,
    UnknownMessageId(i32),
    InvalidComplexHeader,
    UnsupportedStateFlavor(i32),
    InvalidStateCount(u32),
    InvalidCodeCount(u32),
}

/// Decoded `arm_thread_state64_t` (272 bytes).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ArmThreadState64 {
    pub x: [u64; 29],
    pub fp: u64,
    pub lr: u64,
    pub sp: u64,
    pub pc: u64,
    pub cpsr: u32,
    pub pad: u32,
}

impl ArmThreadState64 {
    pub fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        if bytes.len() < ARM_THREAD_STATE64_BYTES {
            return Err(WireError::Truncated);
        }
        let mut x = [0_u64; 29];
        for (i, slot) in x.iter_mut().enumerate() {
            *slot = read_u64_le(bytes, i * 8)?;
        }
        Ok(Self {
            x,
            fp: read_u64_le(bytes, 29 * 8)?,
            lr: read_u64_le(bytes, 30 * 8)?,
            sp: read_u64_le(bytes, 31 * 8)?,
            pc: read_u64_le(bytes, 32 * 8)?,
            cpsr: read_u32_le(bytes, 33 * 8)?,
            pad: read_u32_le(bytes, 33 * 8 + 4)?,
        })
    }

    #[must_use]
    pub fn encode(&self) -> [u8; ARM_THREAD_STATE64_BYTES] {
        let mut out = [0_u8; ARM_THREAD_STATE64_BYTES];
        for (i, &val) in self.x.iter().enumerate() {
            write_u64_le(&mut out, i * 8, val);
        }
        write_u64_le(&mut out, 29 * 8, self.fp);
        write_u64_le(&mut out, 30 * 8, self.lr);
        write_u64_le(&mut out, 31 * 8, self.sp);
        write_u64_le(&mut out, 32 * 8, self.pc);
        write_u32_le(&mut out, 33 * 8, self.cpsr);
        write_u32_le(&mut out, 33 * 8 + 4, self.pad);
        out
    }

    #[must_use]
    pub const fn to_registers(&self, tpidrro: u64) -> Registers {
        Registers {
            x: self.x,
            fp: self.fp,
            lr: self.lr,
            sp: self.sp,
            pc: self.pc,
            cpsr: self.cpsr,
            tpidrro,
        }
    }

    #[must_use]
    pub const fn from_registers(regs: &Registers) -> Self {
        Self {
            x: regs.x,
            fp: regs.fp,
            lr: regs.lr,
            sp: regs.sp,
            pc: regs.pc,
            cpsr: regs.cpsr,
            pad: 0,
        }
    }
}

/// Decoded Mach exception request (either MIG 2405 or MIG 2407).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecodedException {
    pub msg_id: i32,
    pub reply_port: u32,
    pub thread_port: u32,
    pub task_port: u32,
    pub exception: i32,
    pub code: [i64; 2],
    pub code_count: usize,
    pub inline_state: Option<ArmThreadState64>,
}

/// Decoded `libmicroscope_preload.dylib` handoff request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreloadHandoff {
    pub reply_port: u32,
    pub task_port: u32,
    pub pid: u32,
    pub ppid: u32,
    pub is_fork: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(
    clippy::large_enum_variant,
    reason = "stack-allocated zero-heap Mach IPC decode result on hot path"
)]
pub enum DecodedMessage {
    Exception(DecodedException),
    PreloadHandoff(PreloadHandoff),
}

/// Decodes either a MIG exception message (2405 / 2407) or a preload handoff message.
pub fn decode_message(bytes: &[u8]) -> Result<DecodedMessage, WireError> {
    if bytes.len() < MACH_MSG_HEADER_SIZE {
        return Err(WireError::Truncated);
    }
    let id = read_i32_le(bytes, 20)?;
    match id {
        MSG_ID_EXCEPTION_RAISE | MSG_ID_EXCEPTION_RAISE_STATE_IDENTITY => {
            decode_exception(bytes).map(DecodedMessage::Exception)
        }
        MSG_ID_PRELOAD_HANDOFF | MSG_ID_PRELOAD_FORK_HANDOFF => {
            decode_preload_handoff(bytes).map(DecodedMessage::PreloadHandoff)
        }
        other => Err(WireError::UnknownMessageId(other)),
    }
}

/// Decodes a Mach MIG 2405 (`mach_exception_raise`) or 2407
/// (`mach_exception_raise_state_identity`) request buffer.
pub fn decode_exception(bytes: &[u8]) -> Result<DecodedException, WireError> {
    if bytes.len() < 68 {
        return Err(WireError::Truncated);
    }
    let bits = read_u32_le(bytes, 0)?;
    if (bits & MACH_MSGH_BITS_COMPLEX) == 0 {
        return Err(WireError::InvalidComplexHeader);
    }
    let reply_port = read_u32_le(bytes, 8)?;
    let msg_id = read_i32_le(bytes, 20)?;
    if msg_id != MSG_ID_EXCEPTION_RAISE && msg_id != MSG_ID_EXCEPTION_RAISE_STATE_IDENTITY {
        return Err(WireError::UnknownMessageId(msg_id));
    }

    let descriptor_count = read_u32_le(bytes, 24)?;
    if descriptor_count < 2 {
        return Err(WireError::InvalidComplexHeader);
    }
    let thread_port = read_u32_le(bytes, 28)?;
    let task_port = read_u32_le(bytes, 40)?;
    // Skip 8-byte NDR_record at 52..60.
    let exception = read_i32_le(bytes, 60)?;
    let code_i64_count = read_u32_le(bytes, 64)?;
    // `mach_exc.defs`: `type mach_exception_data_t = array[*:2] of int64_t;`
    // `codeCnt` counts 64-bit subcodes (0..=2), each 8 bytes starting at offset 68.
    if code_i64_count > 2 {
        return Err(WireError::InvalidCodeCount(code_i64_count));
    }
    let code_count =
        usize::try_from(code_i64_count).map_err(|_| WireError::InvalidCodeCount(code_i64_count))?;
    let code_bytes = code_count.checked_mul(8).ok_or(WireError::Truncated)?;
    let after_codes = 68_usize
        .checked_add(code_bytes)
        .ok_or(WireError::Truncated)?;
    if bytes.len() < after_codes {
        return Err(WireError::Truncated);
    }

    let mut code = [0_i64; 2];
    if code_count >= 1 {
        code[0] = read_i64_le(bytes, 68)?;
    }
    if code_count >= 2 {
        code[1] = read_i64_le(bytes, 76)?;
    }

    let inline_state = if msg_id == MSG_ID_EXCEPTION_RAISE_STATE_IDENTITY {
        let flavor = read_i32_le(bytes, after_codes)?;
        if flavor != ARM_THREAD_STATE64_FLAVOR {
            return Err(WireError::UnsupportedStateFlavor(flavor));
        }
        let state_count = read_u32_le(bytes, after_codes + 4)?;
        if state_count != ARM_THREAD_STATE64_COUNT {
            return Err(WireError::InvalidStateCount(state_count));
        }
        let state_slice = bytes
            .get(after_codes + 8..after_codes + 8 + ARM_THREAD_STATE64_BYTES)
            .ok_or(WireError::Truncated)?;
        Some(ArmThreadState64::decode(state_slice)?)
    } else {
        None
    };

    Ok(DecodedException {
        msg_id,
        reply_port,
        thread_port,
        task_port,
        exception,
        code,
        code_count,
        inline_state,
    })
}

/// Encodes a MIG 2505 reply for `mach_exception_raise`.
#[must_use]
pub fn encode_reply_2505(reply_port: u32, ret_code: i32) -> [u8; REPLY_2505_SIZE] {
    let mut out = [0_u8; REPLY_2505_SIZE];
    write_u32_le(&mut out, 0, MACH_MSG_TYPE_MOVE_SEND_ONCE);
    write_u32_le(&mut out, 4, u32::try_from(REPLY_2505_SIZE).unwrap_or(36));
    write_u32_le(&mut out, 8, reply_port);
    write_u32_le(&mut out, 12, 0);
    write_u32_le(&mut out, 16, 0);
    write_i32_le(&mut out, 20, MSG_ID_EXCEPTION_RAISE_REPLY);
    out[24..32].copy_from_slice(&NDR_RECORD);
    write_i32_le(&mut out, 32, ret_code);
    out
}

/// Encodes a MIG 2507 reply for `mach_exception_raise_state_identity` with updated
/// `ARM_THREAD_STATE64` registers.
#[must_use]
pub fn encode_reply_2507(
    reply_port: u32,
    ret_code: i32,
    state: &ArmThreadState64,
) -> [u8; REPLY_2507_SIZE] {
    let mut out = [0_u8; REPLY_2507_SIZE];
    write_u32_le(&mut out, 0, MACH_MSG_TYPE_MOVE_SEND_ONCE);
    write_u32_le(&mut out, 4, u32::try_from(REPLY_2507_SIZE).unwrap_or(316));
    write_u32_le(&mut out, 8, reply_port);
    write_u32_le(&mut out, 12, 0);
    write_u32_le(&mut out, 16, 0);
    write_i32_le(&mut out, 20, MSG_ID_EXCEPTION_RAISE_STATE_IDENTITY_REPLY);
    out[24..32].copy_from_slice(&NDR_RECORD);
    write_i32_le(&mut out, 32, ret_code);
    write_i32_le(&mut out, 36, ARM_THREAD_STATE64_FLAVOR);
    write_u32_le(&mut out, 40, ARM_THREAD_STATE64_COUNT);
    out[44..44 + ARM_THREAD_STATE64_BYTES].copy_from_slice(&state.encode());
    out
}

/// Decodes a `libmicroscope_preload.dylib` task-port handoff message.
pub fn decode_preload_handoff(bytes: &[u8]) -> Result<PreloadHandoff, WireError> {
    if bytes.len() < PRELOAD_HANDOFF_SIZE {
        return Err(WireError::Truncated);
    }
    let bits = read_u32_le(bytes, 0)?;
    if (bits & MACH_MSGH_BITS_COMPLEX) == 0 {
        return Err(WireError::InvalidComplexHeader);
    }
    let reply_port = read_u32_le(bytes, 8)?;
    let msg_id = read_i32_le(bytes, 20)?;
    let is_fork = match msg_id {
        MSG_ID_PRELOAD_HANDOFF => false,
        MSG_ID_PRELOAD_FORK_HANDOFF => true,
        _ => return Err(WireError::UnknownMessageId(msg_id)),
    };
    let descriptor_count = read_u32_le(bytes, 24)?;
    if descriptor_count < 1 {
        return Err(WireError::InvalidComplexHeader);
    }
    let task_port = read_u32_le(bytes, 28)?;
    let child_pid = read_u32_le(bytes, 40)?;
    let parent_pid = read_u32_le(bytes, 44)?;
    Ok(PreloadHandoff {
        reply_port,
        task_port,
        pid: child_pid,
        ppid: parent_pid,
        is_fork,
    })
}

/// Encodes the 24-byte `go_ahead` reply releasing a child blocked in `libmicroscope_preload.dylib`.
#[must_use]
pub fn encode_preload_go_ahead(reply_port: u32) -> [u8; MACH_MSG_HEADER_SIZE] {
    encode_preload_reply(reply_port, MSG_ID_PRELOAD_GO_AHEAD)
}

/// Encodes the 24-byte `go_ahead` reply instructing `libmicroscope_preload.dylib`
/// to raise `SIGSTOP` immediately after unblocking (initial launch barrier).
#[must_use]
pub fn encode_preload_go_ahead_stop(reply_port: u32) -> [u8; MACH_MSG_HEADER_SIZE] {
    encode_preload_reply(reply_port, MSG_ID_PRELOAD_GO_AHEAD_STOP)
}

fn encode_preload_reply(reply_port: u32, msg_id: i32) -> [u8; MACH_MSG_HEADER_SIZE] {
    let mut out = [0_u8; MACH_MSG_HEADER_SIZE];
    write_u32_le(&mut out, 0, MACH_MSG_TYPE_MOVE_SEND_ONCE);
    write_u32_le(
        &mut out,
        4,
        u32::try_from(MACH_MSG_HEADER_SIZE).unwrap_or(24),
    );
    write_u32_le(&mut out, 8, reply_port);
    write_u32_le(&mut out, 12, 0);
    write_u32_le(&mut out, 16, 0);
    write_i32_le(&mut out, 20, msg_id);
    out
}

/// Fuzz entrypoint for `fuzz/fuzz_targets/mach_exception.rs`.
pub fn fuzz_mach_exception(data: &[u8]) {
    let _ = decode_message(data);
    let _ = decode_exception(data);
    let _ = decode_preload_handoff(data);
    if let Ok(state) = ArmThreadState64::decode(data) {
        let encoded = state.encode();
        let _ = ArmThreadState64::decode(&encoded);
    }
}

fn read_u32_le(bytes: &[u8], offset: usize) -> Result<u32, WireError> {
    let slice = bytes.get(offset..offset + 4).ok_or(WireError::Truncated)?;
    let arr: [u8; 4] = slice.try_into().map_err(|_| WireError::Truncated)?;
    Ok(u32::from_le_bytes(arr))
}

fn read_i32_le(bytes: &[u8], offset: usize) -> Result<i32, WireError> {
    read_u32_le(bytes, offset).map(u32::cast_signed)
}

fn read_u64_le(bytes: &[u8], offset: usize) -> Result<u64, WireError> {
    let slice = bytes.get(offset..offset + 8).ok_or(WireError::Truncated)?;
    let arr: [u8; 8] = slice.try_into().map_err(|_| WireError::Truncated)?;
    Ok(u64::from_le_bytes(arr))
}

fn read_i64_le(bytes: &[u8], offset: usize) -> Result<i64, WireError> {
    read_u64_le(bytes, offset).map(u64::cast_signed)
}

fn write_u32_le(buf: &mut [u8], offset: usize, value: u32) {
    if let Some(dst) = buf.get_mut(offset..offset + 4) {
        dst.copy_from_slice(&value.to_le_bytes());
    }
}

fn write_i32_le(buf: &mut [u8], offset: usize, value: i32) {
    write_u32_le(buf, offset, value.cast_unsigned());
}

fn write_u64_le(buf: &mut [u8], offset: usize, value: u64) {
    if let Some(dst) = buf.get_mut(offset..offset + 8) {
        dst.copy_from_slice(&value.to_le_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_request_2405(
        reply_port: u32,
        thread_port: u32,
        task_port: u32,
        exception: i32,
        code0: i64,
        code1: i64,
    ) -> Vec<u8> {
        let mut buf = vec![0_u8; 84];
        write_u32_le(
            &mut buf,
            0,
            MACH_MSGH_BITS_COMPLEX | MACH_MSG_TYPE_COPY_SEND,
        );
        write_u32_le(&mut buf, 4, 84);
        write_u32_le(&mut buf, 8, reply_port);
        write_i32_le(&mut buf, 20, MSG_ID_EXCEPTION_RAISE);
        write_u32_le(&mut buf, 24, 2);
        write_u32_le(&mut buf, 28, thread_port);
        write_u32_le(&mut buf, 40, task_port);
        buf[52..60].copy_from_slice(&NDR_RECORD);
        write_i32_le(&mut buf, 60, exception);
        write_u32_le(&mut buf, 64, 2);
        write_u64_le(&mut buf, 68, code0.cast_unsigned());
        write_u64_le(&mut buf, 76, code1.cast_unsigned());
        buf
    }

    fn build_request_2407(
        reply_port: u32,
        thread_port: u32,
        task_port: u32,
        exception: i32,
        code0: i64,
        code1: i64,
        state: &ArmThreadState64,
    ) -> Vec<u8> {
        let mut buf =
            build_request_2405(reply_port, thread_port, task_port, exception, code0, code1);
        write_i32_le(&mut buf, 20, MSG_ID_EXCEPTION_RAISE_STATE_IDENTITY);
        buf.extend_from_slice(&ARM_THREAD_STATE64_FLAVOR.to_le_bytes());
        buf.extend_from_slice(&ARM_THREAD_STATE64_COUNT.to_le_bytes());
        buf.extend_from_slice(&state.encode());
        let total = u32::try_from(buf.len()).unwrap();
        write_u32_le(&mut buf, 4, total);
        buf
    }

    #[test]
    fn decodes_2405_and_encodes_2505_reply() {
        let req = build_request_2405(0x101, 0x202, 0x303, EXC_SOFTWARE, EXC_SOFT_SIGNAL, 17);
        let decoded = decode_exception(&req).expect("decode 2405");
        assert_eq!(decoded.msg_id, MSG_ID_EXCEPTION_RAISE);
        assert_eq!(decoded.reply_port, 0x101);
        assert_eq!(decoded.thread_port, 0x202);
        assert_eq!(decoded.task_port, 0x303);
        assert_eq!(decoded.exception, EXC_SOFTWARE);
        assert_eq!(decoded.code, [EXC_SOFT_SIGNAL, 17]);
        assert_eq!(decoded.inline_state, None);

        let reply = encode_reply_2505(0x101, 0);
        assert_eq!(reply.len(), 36);
        assert_eq!(read_u32_le(&reply, 8).unwrap(), 0x101);
        assert_eq!(
            read_i32_le(&reply, 20).unwrap(),
            MSG_ID_EXCEPTION_RAISE_REPLY
        );
        assert_eq!(&reply[24..32], &NDR_RECORD);
        assert_eq!(read_i32_le(&reply, 32).unwrap(), 0);
    }

    #[test]
    fn decodes_2407_with_inline_arm64_state_and_encodes_2507_reply() {
        let mut state = ArmThreadState64::default();
        state.x[0] = 0xdead_beef;
        state.x[16] = 5;
        state.fp = 0x1_6fdf_f000;
        state.lr = 0x1_0000_4020;
        state.sp = 0x1_6fdf_ef00;
        state.pc = 0x1_0000_3e94;
        state.cpsr = 0x6000_0000;

        let req = build_request_2407(
            0x401,
            0x502,
            0x603,
            EXC_BREAKPOINT,
            EXC_ARM_BREAKPOINT,
            0x1_0000_3e94,
            &state,
        );
        let decoded = decode_exception(&req).expect("decode 2407");
        assert_eq!(decoded.msg_id, MSG_ID_EXCEPTION_RAISE_STATE_IDENTITY);
        assert_eq!(decoded.inline_state, Some(state));

        let mut next = state;
        next.pc += 4;
        let reply = encode_reply_2507(0x401, 0, &next);
        assert_eq!(reply.len(), REPLY_2507_SIZE);
        assert_eq!(
            read_i32_le(&reply, 20).unwrap(),
            MSG_ID_EXCEPTION_RAISE_STATE_IDENTITY_REPLY
        );
        assert_eq!(read_i32_le(&reply, 36).unwrap(), ARM_THREAD_STATE64_FLAVOR);
        assert_eq!(read_u32_le(&reply, 40).unwrap(), ARM_THREAD_STATE64_COUNT);
        assert_eq!(ArmThreadState64::decode(&reply[44..]).unwrap(), next);
    }

    #[test]
    fn decodes_preload_handoff_and_encodes_go_ahead() {
        let mut buf = vec![0_u8; PRELOAD_HANDOFF_SIZE];
        write_u32_le(
            &mut buf,
            0,
            MACH_MSGH_BITS_COMPLEX | MACH_MSG_TYPE_COPY_SEND,
        );
        write_u32_le(&mut buf, 4, u32::try_from(PRELOAD_HANDOFF_SIZE).unwrap());
        write_u32_le(&mut buf, 8, 0x777);
        write_i32_le(&mut buf, 20, MSG_ID_PRELOAD_HANDOFF);
        write_u32_le(&mut buf, 24, 1);
        write_u32_le(&mut buf, 28, 0x888);
        write_u32_le(&mut buf, 40, 4242);
        write_u32_le(&mut buf, 44, 1234);

        let handoff = decode_preload_handoff(&buf).expect("decode preload");
        assert_eq!(
            handoff,
            PreloadHandoff {
                reply_port: 0x777,
                task_port: 0x888,
                pid: 4242,
                ppid: 1234,
                is_fork: false,
            }
        );

        write_i32_le(&mut buf, 20, MSG_ID_PRELOAD_FORK_HANDOFF);
        let fork_handoff = decode_preload_handoff(&buf).expect("decode fork preload");
        assert!(fork_handoff.is_fork);
        assert_eq!(fork_handoff.pid, 4242);

        let go = encode_preload_go_ahead(0x777);
        assert_eq!(go.len(), 24);
        assert_eq!(read_u32_le(&go, 8).unwrap(), 0x777);
        assert_eq!(read_i32_le(&go, 20).unwrap(), MSG_ID_PRELOAD_GO_AHEAD);
    }

    #[test]
    fn rejects_truncated_and_malformed_messages_without_panicking() {
        for len in 0..80 {
            let zeros = vec![0_u8; len];
            assert!(decode_message(&zeros).is_err());
            fuzz_mach_exception(&zeros);
        }
        let mut bad_count = build_request_2405(1, 2, 3, EXC_BREAKPOINT, 1, 0);
        write_u32_le(&mut bad_count, 64, 999);
        assert_eq!(
            decode_exception(&bad_count),
            Err(WireError::InvalidCodeCount(999))
        );
    }
}
