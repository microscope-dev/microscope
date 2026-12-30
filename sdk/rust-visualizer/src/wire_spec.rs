//! Shared `microscope_visual_v1` binary wire constants, tags, and typed-array
//! descriptors used by both the host (`crates/microscope-visual`) and the guest
//! SDK (`sdk/rust-visualizer`).

pub const MAX_SIDE_U32: u32 = 32_768;
pub const MAX_VALUE_DEPTH: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ArrayKind {
    U8 = 0,
    U8Clamped = 1,
    I8 = 2,
    U16 = 3,
    I16 = 4,
    U32 = 5,
    I32 = 6,
    U64 = 7,
    I64 = 8,
    F32 = 9,
    F64 = 10,
}

impl ArrayKind {
    #[must_use]
    pub const fn from_tag(tag: u8) -> Option<Self> {
        match tag {
            0 => Some(Self::U8),
            1 => Some(Self::U8Clamped),
            2 => Some(Self::I8),
            3 => Some(Self::U16),
            4 => Some(Self::I16),
            5 => Some(Self::U32),
            6 => Some(Self::I32),
            7 => Some(Self::U64),
            8 => Some(Self::I64),
            9 => Some(Self::F32),
            10 => Some(Self::F64),
            _ => None,
        }
    }

    #[must_use]
    pub const fn element_size(self) -> usize {
        match self {
            Self::U8 | Self::U8Clamped | Self::I8 => 1,
            Self::U16 | Self::I16 => 2,
            Self::U32 | Self::I32 | Self::F32 => 4,
            Self::U64 | Self::I64 | Self::F64 => 8,
        }
    }

    #[must_use]
    pub const fn size(self) -> usize {
        self.element_size()
    }
}

pub mod value_tag {
    pub const NULL: u8 = 0;
    pub const FALSE: u8 = 1;
    pub const TRUE: u8 = 2;
    pub const NUM: u8 = 3;
    pub const INT: u8 = 4;
    pub const WIDE: u8 = 5;
    pub const STR: u8 = 6;
    pub const LIST: u8 = 7;
    pub const RECORD: u8 = 8;
    pub const ARRAY: u8 = 9;
    pub const TABLE: u8 = 10;
    pub const ENUM: u8 = 11;
    pub const MAP: u8 = 12;
}

pub mod column_tag {
    pub const NULLS: u8 = 0;
    pub const F64: u8 = 1;
    pub const I128: u8 = 2;
    pub const BOOL: u8 = 3;
    pub const STR: u8 = 4;
    pub const ANY: u8 = 5;
}

pub mod answer_tag {
    pub const DRAWING: u8 = 0;
    pub const ERROR: u8 = 1;
    pub const CONTROLS: u8 = 2;
}

pub mod control_tag {
    pub const SLIDER: u8 = 0;
    pub const TOGGLE: u8 = 1;
    pub const CHOICE: u8 = 2;
}

pub mod meaning_tag {
    pub const NONE: u8 = 0;
    pub const SHOWS: u8 = 1;
    pub const TIME: u8 = 2;
}

pub mod shape_tag {
    pub const RECT: u8 = 0;
    pub const CIRCLE: u8 = 1;
    pub const LINE: u8 = 2;
    pub const POLYLINE: u8 = 3;
    pub const POLYGON: u8 = 4;
    pub const PATH: u8 = 5;
    pub const TEXT: u8 = 6;
    pub const GROUP: u8 = 7;
    pub const IMAGE: u8 = 8;
}
