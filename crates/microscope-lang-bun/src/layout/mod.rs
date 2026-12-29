//! Versioned `JavaScriptCore` and Bun struct layouts generated from pinned headers.

use std::fmt;

/// Target CPU architecture for a generated Bun/JSC layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Arch {
    X86_64 = 1,
    Aarch64 = 2,
}

impl Arch {
    #[must_use]
    pub const fn from_u8(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::X86_64),
            2 => Some(Self::Aarch64),
            _ => None,
        }
    }
}

/// Struct field offsets needed to read Bun/JavaScriptCore frames from live memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u16)]
pub enum Field {
    CallFrameCodeBlock = 0,
    CallFrameCallee = 1,
    CallFrameArgumentCount = 2,
    CallFrameCallSiteIndex = 3,
    JSCellType = 4,
    JSFunctionExecutableOrRareData = 5,
    FunctionRareDataExecutable = 6,
    ScriptExecutableSourceProvider = 7,
    ScriptExecutableSourceStartOffset = 8,
    FunctionExecutableUnlinked = 9,
    UnlinkedFunctionExecutableEcmaName = 10,
    UnlinkedFunctionExecutableNameIsDeferred = 11,
    UnlinkedFunctionExecutableMembersAreDeferred = 12,
    UnlinkedFunctionExecutablePendingDecoder = 13,
    UnlinkedFunctionExecutablePendingRecord = 14,
    DecoderPayload = 15,
    DecoderPayloadSize = 16,
    DecoderExternalStrings = 17,
    DecoderStringTableBytes = 18,
    DecoderStringTableCount = 19,
    CodeBlockUnlinkedCode = 20,
    CodeBlockOwnerExecutable = 21,
    CodeBlockJitCode = 22,
    UnlinkedCodeBlockInstructions = 23,
    UnlinkedCodeBlockExpressionInfo = 24,
    UnlinkedCodeBlockCachedExpressionInfo = 25,
    InstructionStreamBytes = 26,
    UnlinkedCodeBlockCodeTypeByte = 27,
    UnlinkedCodeBlockCodeTypeMask = 28,
    JitCodeJitType = 29,
    BaselineJitCodePcMap = 30,
    DfgJitCodeCommon = 31,
    FtlJitCodeCommon = 32,
    DfgCommonCodeOrigins = 33,
    DfgCommonPcMap = 34,
    CodeOriginPoolBuffer = 35,
    CodeOriginPoolSize = 36,
    InlineCallFrameBaselineCodeBlock = 37,
    InlineCallFrameDirectCaller = 38,
    PcMapCompressedPcSize = 39,
    PcMapCompressedOriginsSize = 40,
    PcMapCompressedPcs = 41,
    PcMapCompressedOrigins = 42,
    PcMapRangeStart = 43,
    PcMapRangeEnd = 44,
    ExpressionInfoChapters = 45,
    ExpressionInfoEncoded = 46,
    ExpressionInfoExtensions = 47,
    ExpressionInfoBorrowedPayload = 48,
    ExpressionInfoSize = 49,
    SourceProviderOriginUrl = 50,
    SourceProviderUrl = 51,
    SourceProviderStartLine = 52,
    SourceProviderStartColumn = 53,
    StringSourceProviderSource = 54,
    ZigSourceProviderBunVm = 55,
    ZigSourceProviderSource = 56,
    StringImplLength = 57,
    StringImplData = 58,
    StringImplHashAndFlags = 59,
}

impl Field {
    pub const COUNT: usize = 60;
}

/// Enum values, tag masks, and sizes extracted from `JavaScriptCore` headers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u16)]
pub enum Constant {
    JSFunctionType = 0,
    InternalFunctionType = 1,
    FunctionExecutableType = 2,
    ModuleProgramExecutableType = 3,
    ProgramExecutableType = 4,
    EvalExecutableType = 5,
    JSFunctionRareDataTag = 6,
    JitTypeInterpreterThunk = 7,
    JitTypeBaseline = 8,
    JitTypeDfg = 9,
    JitTypeFtl = 10,
    CodeTypeGlobal = 11,
    CodeTypeEval = 12,
    CodeTypeFunction = 13,
    CodeTypeModule = 14,
    StringImplFlag8Bit = 15,
    EffectiveAddressWidth = 16,
    CachedFunctionExecutableMetadataSize = 17,
}

impl Constant {
    pub const COUNT: usize = 18;
}

/// Semantic Bun release version (`major.minor.patch`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BunVersion {
    pub major: u16,
    pub minor: u16,
    pub patch: u16,
}

impl BunVersion {
    /// Parses a `major.minor.patch` prefix (ignoring any `-canary...` suffix).
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let core = text
            .trim()
            .strip_prefix('v')
            .unwrap_or_else(|| text.trim())
            .split(|c: char| !c.is_ascii_digit() && c != '.')
            .next()?;
        let mut parts = core.split('.');
        let major = parts.next()?.parse::<u16>().ok()?;
        let minor = parts.next()?.parse::<u16>().ok()?;
        let patch = parts.next()?.parse::<u16>().ok()?;
        Some(Self {
            major,
            minor,
            patch,
        })
    }
}

impl fmt::Display for BunVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// Complete set of offsets and constants for one Bun release and architecture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BunLayout {
    pub version: String,
    pub webkit_commit: String,
    pub arch: Arch,
    fields: [u32; Field::COUNT],
    constants: [u64; Constant::COUNT],
}

impl BunLayout {
    #[must_use]
    pub fn from_generated(
        version: &str,
        webkit_commit: &str,
        arch: Arch,
        field_pairs: &[(Field, usize)],
        const_pairs: &[(Constant, u64)],
    ) -> Option<Self> {
        let mut fields = [u32::MAX; Field::COUNT];
        for &(field, value) in field_pairs {
            let slot = fields.get_mut(field as usize)?;
            *slot = u32::try_from(value).ok()?;
        }
        if fields.contains(&u32::MAX) {
            return None;
        }

        let mut constants = [u64::MAX; Constant::COUNT];
        for &(constant, value) in const_pairs {
            let slot = constants.get_mut(constant as usize)?;
            *slot = value;
        }
        if constants.contains(&u64::MAX) {
            return None;
        }

        Some(Self {
            version: version.to_owned(),
            webkit_commit: webkit_commit.to_owned(),
            arch,
            fields,
            constants,
        })
    }

    pub(crate) fn apply_overrides(
        &mut self,
        version: &str,
        webkit_commit: &str,
        arch: Arch,
        field_pairs: &[(Field, usize)],
        const_pairs: &[(Constant, u64)],
    ) -> Option<()> {
        version.clone_into(&mut self.version);
        webkit_commit.clone_into(&mut self.webkit_commit);
        self.arch = arch;
        for &(field, value) in field_pairs {
            let slot = self.fields.get_mut(field as usize)?;
            *slot = u32::try_from(value).ok()?;
        }
        for &(constant, value) in const_pairs {
            let slot = self.constants.get_mut(constant as usize)?;
            *slot = value;
        }
        Some(())
    }

    #[must_use]
    pub const fn field(&self, field: Field) -> u64 {
        let idx = field as usize;
        #[allow(
            clippy::indexing_slicing,
            reason = "index is bounds-checked immediately above inside a const fn"
        )]
        if idx < self.fields.len() {
            self.fields[idx] as u64
        } else {
            0
        }
    }

    #[must_use]
    pub const fn constant(&self, constant: Constant) -> u64 {
        let idx = constant as usize;
        #[allow(
            clippy::indexing_slicing,
            reason = "index is bounds-checked immediately above inside a const fn"
        )]
        if idx < self.constants.len() {
            self.constants[idx]
        } else {
            0
        }
    }

    pub(crate) fn encode_into(&self, out: &mut Vec<u8>) {
        write_str(out, &self.version);
        write_str(out, &self.webkit_commit);
        out.push(self.arch as u8);
        let field_count = u16::try_from(Field::COUNT).unwrap_or(u16::MAX);
        out.extend_from_slice(&field_count.to_le_bytes());
        for &v in &self.fields {
            out.extend_from_slice(&v.to_le_bytes());
        }
        let const_count = u16::try_from(Constant::COUNT).unwrap_or(u16::MAX);
        out.extend_from_slice(&const_count.to_le_bytes());
        for &v in &self.constants {
            out.extend_from_slice(&v.to_le_bytes());
        }
    }

    pub(crate) fn decode_from(bytes: &[u8], pos: &mut usize) -> Option<Self> {
        let version = read_str(bytes, pos)?;
        let webkit_commit = read_str(bytes, pos)?;
        let arch = Arch::from_u8(read_u8(bytes, pos)?)?;
        let field_count = usize::from(read_u16(bytes, pos)?);
        if field_count != Field::COUNT {
            return None;
        }
        let mut fields = [0_u32; Field::COUNT];
        for slot in &mut fields {
            *slot = read_u32(bytes, pos)?;
        }
        let const_count = usize::from(read_u16(bytes, pos)?);
        if const_count != Constant::COUNT {
            return None;
        }
        let mut constants = [0_u64; Constant::COUNT];
        for slot in &mut constants {
            *slot = read_u64(bytes, pos)?;
        }
        Some(Self {
            version,
            webkit_commit,
            arch,
            fields,
            constants,
        })
    }
}

pub(crate) fn write_str(out: &mut Vec<u8>, s: &str) {
    let bytes = s.as_bytes();
    let len = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
    out.extend_from_slice(&len.to_le_bytes());
    let take = usize::try_from(len).unwrap_or(bytes.len());
    if let Some(slice) = bytes.get(..take) {
        out.extend_from_slice(slice);
    }
}

pub(crate) fn read_u8(bytes: &[u8], pos: &mut usize) -> Option<u8> {
    let b = *bytes.get(*pos)?;
    *pos += 1;
    Some(b)
}

pub(crate) fn read_u16(bytes: &[u8], pos: &mut usize) -> Option<u16> {
    let end = pos.checked_add(2)?;
    let slice = bytes.get(*pos..end)?;
    *pos = end;
    Some(u16::from_le_bytes(slice.try_into().ok()?))
}

pub(crate) fn read_u32(bytes: &[u8], pos: &mut usize) -> Option<u32> {
    let end = pos.checked_add(4)?;
    let slice = bytes.get(*pos..end)?;
    *pos = end;
    Some(u32::from_le_bytes(slice.try_into().ok()?))
}

pub(crate) fn read_u64(bytes: &[u8], pos: &mut usize) -> Option<u64> {
    let end = pos.checked_add(8)?;
    let slice = bytes.get(*pos..end)?;
    *pos = end;
    Some(u64::from_le_bytes(slice.try_into().ok()?))
}

pub(crate) fn read_str(bytes: &[u8], pos: &mut usize) -> Option<String> {
    let len = usize::try_from(read_u32(bytes, pos)?).ok()?;
    let end = pos.checked_add(len)?;
    let slice = bytes.get(*pos..end)?;
    *pos = end;
    std::str::from_utf8(slice).ok().map(str::to_owned)
}
