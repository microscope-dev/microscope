//! Declarative columnar table codec generator for `USCOPEOB v2` sections.
//!
//! Each table declares `(col_idx, field, encoding)` once; `define_columnar_codec!`
//! generates the matching encoder, decoder, and decode-budget metadata so column
//! indices and encodings cannot drift between write and read paths.

/// Defines columnar encode/decode functions (and decode-budget helpers) from a
/// single `(col_idx => field: encoding)` schema declaration.
///
/// Supports two table layouts:
/// - `soa`: whole-section Struct-of-Arrays [`crate::capture::Capture`] tables in
///   `object::tables`.
/// - `telemetry`: row-oriented OTLP telemetry tables (`Logs`, `Spans`,
///   `MetricSeries`, `MetricPoints`, `MetricHistograms`) in `object::telemetry`.
macro_rules! define_columnar_codec {
    // -----------------------------------------------------------------------
    // SoA Capture tables (single declaration -> encoder + decoder + budget)
    // -----------------------------------------------------------------------
    (
        soa $(
            $name:ident {
                section: $section:expr,
                table: $table_ty:ident,
                field: $cap_field:ident,
                $( timed: $timed_field:ident, )?
                budget_extra: $budget_extra:expr,
                columns: [
                    $( $col:expr => $field:ident : $enc:ident $( ( $($arg:tt)* ) )? ),* $(,)?
                ]
                $(, derived: [
                    $( $dfield:ident : $dkind:ident $( ( $($darg:tt)* ) )? ),* $(,)?
                ] )?
            }
        )*
    ) => {
        $(
            $crate::object::columnar::define_soa_codec_item! {
                $name {
                    section: $section,
                    table: $table_ty,
                    field: $cap_field,
                    $( timed: $timed_field, )?
                    columns: [ $( $col => $field : $enc $( ( $($arg)* ) )? ),* ]
                    $(, derived: [ $( $dfield : $dkind $( ( $($darg)* ) )? ),* ] )?
                }
            }
        )*

        pub(super) const fn soa_codec_budget_entries(capture: &crate::capture::Capture) -> [(usize, usize, usize); $crate::object::columnar::count_idents!($($name)*)] {
            [
                $(
                    (capture.$cap_field.len(), $table_ty::ROW_BYTES, $budget_extra),
                )*
            ]
        }
    };

    // -----------------------------------------------------------------------
    // Row-oriented Telemetry tables (encode_* + decode_* + row budget check)
    // -----------------------------------------------------------------------
    (
        telemetry $encode_fn:ident / $decode_fn:ident {
            section: $section:expr,
            time_unit: $time_unit:expr,
            record: $record_ty:ident,
            $( base_ts: $base_ts:ident, )?
            columns: [
                $( $col:expr => $field:ident : $enc:ident $( ( $($arg:tt)* ) )? ),+ $(,)?
            ]
            $(, defaults: [ $( $def_field:ident : $def_expr:expr ),* $(,)? ] )?
        }
    ) => {
        fn $encode_fn<'a>(
            records: &'a [$record_ty],
            strs: &mut super::StringTableBuilder<'a>,
            key: u64,
            zstd_level: i32,
        ) -> Result<crate::object::EncodedSection, crate::object::ObjectError> {
            let n = records.len();
            $(
                let mut $field = $crate::object::columnar::telem_buf_init!(n, $enc);
            )+
            for rec in records {
                $(
                    $crate::object::columnar::telem_buf_push!($field, rec, strs, $field, $enc $( ( $($arg)* ) )?);
                )+
            }
            let base_ts: i64 = $crate::object::columnar::telem_base_ts!($( $base_ts )?);
            let mut w = crate::object::codec::SectionWriter::new(
                $section,
                crate::object::tables::TABLE_VERSION,
                $time_unit,
                super::count_u32(n)?,
                base_ts,
                zstd_level,
            );
            $(
                $crate::object::columnar::telem_col_write!(w, $col, $field, $enc);
            )+
            w.finish(key)
        }

        fn $decode_fn(
            sec: &crate::object::RawSection<'_>,
            strs: &super::StringTable,
            budget: &crate::object::codec::DecodeBudget,
        ) -> Result<Vec<$record_ty>, crate::object::ObjectError> {
            let reader = super::open_section(sec.bytes, $section, budget)?;
            let n = reader.rows as usize;
            let mut records = Vec::with_capacity(n);
            if n == 0 {
                return Ok(records);
            }
            let page = reader.read_single_page()?;
            $(
                $crate::object::columnar::telem_col_read!(page, n, budget, $col, $field, $enc);
            )+
            budget.take(n.saturating_mul(size_of::<$record_ty>()))?;
            for i in 0..n {
                records.push($record_ty {
                    $(
                        $field: $crate::object::columnar::telem_row_val!(
                            i, strs, budget, $field, $enc $( ( $($arg)* ) )?
                        ),
                    )+
                    $(
                        $(
                            $def_field: $def_expr,
                        )*
                    )?
                });
            }
            Ok(records)
        }
    };
}

macro_rules! count_idents {
    () => { 0_usize };
    ($head:ident $($tail:ident)*) => { 1_usize + $crate::object::columnar::count_idents!($($tail)*) };
}

macro_rules! define_soa_codec_item {
    (
        $name:ident {
            section: $section:expr,
            table: $table_ty:ident,
            field: $cap_field:ident,
            $( timed: $timed_field:ident, )?
            columns: [
                $( $col:expr => $field:ident : $enc:ident $( ( $($arg:tt)* ) )? ),*
            ]
            $(, derived: [
                $( $dfield:ident : $dkind:ident $( ( $($darg:tt)* ) )? ),*
            ] )?
        }
    ) => {
        pub(super) mod $name {
            use super::*;

            pub(in crate::object::tables) fn encode(
                capture: &crate::capture::Capture,
                ctx: &super::encode_core::EncodeCtx<'_>,
                sections: &mut Vec<crate::object::EncodedSection>,
            ) -> Result<(), crate::object::ObjectError> {
                let table = &capture.$cap_field;
                if table.is_empty() {
                    return Ok(());
                }
                let mut w = $crate::object::columnar::soa_new_writer!(ctx, $section, table $(, $timed_field )?);
                $(
                    $crate::object::columnar::soa_col_encode!(w, table, ctx, $col, $field, $enc $( ( $($arg)* ) )?);
                )*
                sections.push(w.finish(ctx.key)?);
                Ok(())
            }

            pub(in crate::object::tables) fn decode(
                by_kind: &std::collections::BTreeMap<crate::object::SectionKind, crate::object::RawSection<'_>>,
                str_map: &super::StringDecodeMap,
                budget: &crate::object::codec::DecodeBudget,
                capture: &mut crate::capture::Capture,
            ) -> Result<(), crate::object::ObjectError> {
                let Some(sec) = by_kind.get(&$section) else {
                    return Ok(());
                };
                let _ = str_map;
                let r = super::decode::open_table_section(sec.bytes, $section, budget)?;
                let n = r.rows as usize;
                let p = r.read_single_page()?;
                $(
                    $crate::object::columnar::soa_col_decode!(r, p, n, str_map, $col, $field, $enc $( ( $($arg)* ) )?);
                )*
                $(
                    $crate::object::columnar::soa_col_post_decode!(r, $field, $enc);
                )*
                $(
                    $(
                        $crate::object::columnar::soa_derived_decode!(r, n, $dfield, $dkind $( ( $($darg)* ) )?);
                    )*
                )?
                capture.$cap_field = $table_ty {
                    $( $field, )*
                    $( $( $dfield, )* )?
                };
                Ok(())
            }
        }
    };
}

macro_rules! soa_new_writer {
    ($ctx:ident, $section:expr, $table:ident) => {
        $ctx.writer($section, $table.len())?
    };
    ($ctx:ident, $section:expr, $table:ident, $timed_field:ident) => {
        $ctx.timed_writer($section, $table.len(), &$table.$timed_field)?
    };
}

macro_rules! soa_col_encode {
    ($w:ident, $table:ident, $ctx:ident, $col:expr, $field:ident, str_delta) => {
        $w.str_delta($col, &$table.$field, $ctx.str_map)?;
    };
    ($w:ident, $table:ident, $ctx:ident, $col:expr, $field:ident, u32_delta) => {
        $w.u32_delta($col, &$table.$field)?;
    };
    ($w:ident, $table:ident, $ctx:ident, $col:expr, $field:ident, u32_plain) => {
        $w.u32_plain($col, &$table.$field)?;
    };
    ($w:ident, $table:ident, $ctx:ident, $col:expr, $field:ident, u32_dict) => {
        $w.u32_dict($col, &$table.$field)?;
    };
    ($w:ident, $table:ident, $ctx:ident, $col:expr, $field:ident, u8_plain) => {
        $w.u8_plain($col, &$table.$field)?;
    };
    ($w:ident, $table:ident, $ctx:ident, $col:expr, $field:ident, u64_delta) => {
        $w.u64_delta($col, &$table.$field)?;
    };
    ($w:ident, $table:ident, $ctx:ident, $col:expr, $field:ident, u64_plain) => {
        $w.u64_plain($col, &$table.$field)?;
    };
    ($w:ident, $table:ident, $ctx:ident, $col:expr, $field:ident, u64_rel($key_col:expr, $anchor:ident)) => {
        $w.u64_rel($col, $key_col, &$table.$field, &$table.$anchor)?;
    };
    ($w:ident, $table:ident, $ctx:ident, $col:expr, $field:ident, i64_zigzag_plain) => {
        $w.i64_zigzag_plain($col, &$table.$field)?;
    };
    ($w:ident, $table:ident, $ctx:ident, $col:expr, $field:ident, stack_delta) => {
        $w.stack_delta($col, &$table.$field, $ctx.old_to_dfs)?;
    };
    ($w:ident, $table:ident, $ctx:ident, $col:expr, $field:ident, time_delta) => {
        let _ = $w.time_delta($col, &$table.$field)?;
    };
    ($w:ident, $table:ident, $ctx:ident, $col:expr, $field:ident, time_anchor) => {
        let $field = $w.time_delta($col, &$table.$field)?;
    };
    ($w:ident, $table:ident, $ctx:ident, $col:expr, $field:ident, time_rel($key_col:expr, $anchor:ident)) => {
        $w.time_rel($col, $key_col, &$table.$field, &$anchor)?;
    };
    ($w:ident, $table:ident, $ctx:ident, $col:expr, $field:ident, fixed_bytes_16) => {
        $w.bytes_col(
            $col,
            zerocopy::IntoBytes::as_bytes($table.$field.as_slice()),
        )?;
    };
}

macro_rules! soa_col_decode {
    ($r:ident, $p:ident, $n:ident, $str_map:ident, $col:expr, $field:ident, str_delta) => {
        let $field = super::read_string_col(
            &$p,
            crate::object::codec::WHOLE_SECTION_GROUP,
            $col,
            $n,
            $str_map,
        )?;
    };
    ($r:ident, $p:ident, $n:ident, $str_map:ident, $col:expr, $field:ident, u32_delta) => {
        let $field = super::read_u32_col(&$p, crate::object::codec::WHOLE_SECTION_GROUP, $col, $n)?;
    };
    ($r:ident, $p:ident, $n:ident, $str_map:ident, $col:expr, $field:ident, u32_plain) => {
        let $field = super::read_u32_col(&$p, crate::object::codec::WHOLE_SECTION_GROUP, $col, $n)?;
    };
    ($r:ident, $p:ident, $n:ident, $str_map:ident, $col:expr, $field:ident, u32_dict) => {
        let $field = super::read_u32_col(&$p, crate::object::codec::WHOLE_SECTION_GROUP, $col, $n)?;
    };
    ($r:ident, $p:ident, $n:ident, $str_map:ident, $col:expr, $field:ident, u8_plain) => {
        let $field = super::read_u8_col(&$p, crate::object::codec::WHOLE_SECTION_GROUP, $col, $n)?;
    };
    ($r:ident, $p:ident, $n:ident, $str_map:ident, $col:expr, $field:ident, u64_delta) => {
        let $field =
            super::read_delta_u64_col(&$p, crate::object::codec::WHOLE_SECTION_GROUP, $col, $n)?;
    };
    ($r:ident, $p:ident, $n:ident, $str_map:ident, $col:expr, $field:ident, u64_plain) => {
        let $field =
            super::read_delta_u64_col(&$p, crate::object::codec::WHOLE_SECTION_GROUP, $col, $n)?;
    };
    ($r:ident, $p:ident, $n:ident, $str_map:ident, $col:expr, $field:ident, u64_rel($key_col:expr, $anchor:ident)) => {
        let raw = super::read_u64_col(&$p, crate::object::codec::WHOLE_SECTION_GROUP, $col, $n)?;
        super::decode::charge_rows::<u64>(&$r, $n)?;
        let $field = crate::object::codec::relative_decode_u64(&raw, &$anchor)?;
    };
    ($r:ident, $p:ident, $n:ident, $str_map:ident, $col:expr, $field:ident, i64_zigzag_plain) => {
        let raw = super::read_u64_col(&$p, crate::object::codec::WHOLE_SECTION_GROUP, $col, $n)?;
        let $field: Vec<i64> = raw
            .into_iter()
            .map(crate::object::codec::zigzag_decode)
            .collect();
    };
    ($r:ident, $p:ident, $n:ident, $str_map:ident, $col:expr, $field:ident, stack_delta) => {
        let $field = super::read_u32_col(&$p, crate::object::codec::WHOLE_SECTION_GROUP, $col, $n)?;
    };
    ($r:ident, $p:ident, $n:ident, $str_map:ident, $col:expr, $field:ident, time_delta) => {
        let $field = super::read_time_col(
            &$p,
            $r.time_unit,
            $r.base_time,
            crate::object::codec::WHOLE_SECTION_GROUP,
            $col,
            $n,
        )?;
    };
    ($r:ident, $p:ident, $n:ident, $str_map:ident, $col:expr, $field:ident, time_anchor) => {
        let mut $field = super::read_time_units_col(
            &$p,
            $r.base_time,
            crate::object::codec::WHOLE_SECTION_GROUP,
            $col,
            $n,
        )?;
    };
    ($r:ident, $p:ident, $n:ident, $str_map:ident, $col:expr, $field:ident, time_rel($key_col:expr, $anchor:ident)) => {
        let $field = super::read_relative_time_col(
            &$p,
            $r.time_unit,
            crate::object::codec::WHOLE_SECTION_GROUP,
            $col,
            &$anchor,
        )?;
    };
    ($r:ident, $p:ident, $n:ident, $str_map:ident, $col:expr, $field:ident, fixed_bytes_16) => {
        let raw_bytes = $p
            .column(crate::object::codec::WHOLE_SECTION_GROUP, $col)?
            .data;
        if raw_bytes.len() != $n.saturating_mul(16) {
            return Err(crate::object::ObjectError::Layout(
                "module digest column length mismatch".into(),
            ));
        }
        super::decode::charge_rows::<[u8; 16]>(&$r, $n)?;
        let $field: Vec<[u8; 16]> = raw_bytes.as_chunks::<16>().0.to_vec();
    };
}

macro_rules! soa_col_post_decode {
    ($r:ident, $field:ident, time_anchor) => {
        super::units_to_nanos_in_place(&mut $field, $r.time_unit);
    };
    ($r:ident, $field:ident, $other:ident) => {};
}

macro_rules! soa_derived_decode {
    ($r:ident, $n:ident, $field:ident, prefix_sum($src:ident)) => {
        super::decode::charge_rows::<u32>(&$r, $n)?;
        let $field = super::prefix_sum_u32(&$src);
    };
    ($r:ident, $n:ident, $field:ident, fill_none) => {
        super::decode::charge_rows::<u32>(&$r, $n)?;
        let $field = vec![crate::capture::records::NONE; $n];
    };
}

// ---------------------------------------------------------------------------
// Telemetry column encoding/decoding helpers
// ---------------------------------------------------------------------------

macro_rules! telem_base_ts {
    () => {
        0_i64
    };
    ($ts_field:ident) => {
        $ts_field.first().copied().unwrap_or(0)
    };
}

macro_rules! telem_buf_init {
    ($n:ident, i64_delta) => {
        Vec::<i64>::with_capacity($n)
    };
    ($n:ident, i64_rel_zz) => {
        Vec::<u64>::with_capacity($n)
    };
    ($n:ident, fixed_16) => {
        Vec::<u8>::with_capacity($n.saturating_mul(16))
    };
    ($n:ident, u64) => {
        Vec::<u64>::with_capacity($n)
    };
    ($n:ident, u32) => {
        Vec::<u32>::with_capacity($n)
    };
    ($n:ident, u8) => {
        Vec::<u8>::with_capacity($n)
    };
    ($n:ident, i8) => {
        Vec::<u8>::with_capacity($n)
    };
    ($n:ident, bool) => {
        Vec::<u8>::with_capacity($n)
    };
    ($n:ident, i32_zz) => {
        Vec::<u64>::with_capacity($n)
    };
    ($n:ident, f64) => {
        Vec::<u8>::with_capacity($n.saturating_mul(8))
    };
    ($n:ident, str) => {
        Vec::<u32>::with_capacity($n)
    };
    ($n:ident, f64_slice) => {
        Vec::<u8>::new()
    };
    ($n:ident, u64_slice) => {
        Vec::<u8>::new()
    };
    ($n:ident, kv_map) => {
        Vec::<u8>::new()
    };
}

macro_rules! telem_buf_push {
    ($buf:ident, $rec:ident, $strs:ident, $field:ident, i64_delta) => {
        $buf.push($rec.$field);
    };
    ($buf:ident, $rec:ident, $strs:ident, $field:ident, i64_rel_zz($anchor:ident)) => {
        $buf.push(crate::object::codec::zigzag_encode(
            $rec.$field.saturating_sub($rec.$anchor),
        ));
    };
    ($buf:ident, $rec:ident, $strs:ident, $field:ident, fixed_16) => {
        $buf.extend_from_slice(&$rec.$field);
    };
    ($buf:ident, $rec:ident, $strs:ident, $field:ident, u64) => {
        $buf.push($rec.$field);
    };
    ($buf:ident, $rec:ident, $strs:ident, $field:ident, u32) => {
        $buf.push($rec.$field);
    };
    ($buf:ident, $rec:ident, $strs:ident, $field:ident, u8) => {
        $buf.push($rec.$field);
    };
    ($buf:ident, $rec:ident, $strs:ident, $field:ident, i8) => {
        $buf.push($rec.$field.to_le_bytes()[0]);
    };
    ($buf:ident, $rec:ident, $strs:ident, $field:ident, bool) => {
        $buf.push(u8::from($rec.$field));
    };
    ($buf:ident, $rec:ident, $strs:ident, $field:ident, i32_zz) => {
        $buf.push(crate::object::codec::zigzag_encode(i64::from($rec.$field)));
    };
    ($buf:ident, $rec:ident, $strs:ident, $field:ident, f64) => {
        $buf.extend_from_slice(&$rec.$field.to_le_bytes());
    };
    ($buf:ident, $rec:ident, $strs:ident, $field:ident, str) => {
        $buf.push($strs.intern(&$rec.$field));
    };
    ($buf:ident, $rec:ident, $strs:ident, $field:ident, f64_slice) => {
        super::write_f64_slice(&$rec.$field, &mut $buf);
    };
    ($buf:ident, $rec:ident, $strs:ident, $field:ident, u64_slice) => {
        super::write_u64_slice(&$rec.$field, &mut $buf);
    };
    ($buf:ident, $rec:ident, $strs:ident, $field:ident, kv_map) => {
        super::write_kv_map(&$rec.$field, $strs, &mut $buf);
    };
}

macro_rules! telem_col_write {
    ($w:ident, $col:expr, $buf:ident, i64_delta) => {
        let deltas = super::encode_i64_deltas(&$buf);
        $w.add_u64_smart(
            crate::object::codec::WHOLE_SECTION_GROUP,
            $col,
            &deltas,
            true,
        )?;
    };
    ($w:ident, $col:expr, $buf:ident, i64_rel_zz) => {
        $w.add_u64_smart(
            crate::object::codec::WHOLE_SECTION_GROUP,
            $col,
            &$buf,
            false,
        )?;
    };
    ($w:ident, $col:expr, $buf:ident, u64) => {
        $w.add_u64_smart(
            crate::object::codec::WHOLE_SECTION_GROUP,
            $col,
            &$buf,
            false,
        )?;
    };
    ($w:ident, $col:expr, $buf:ident, i32_zz) => {
        $w.add_u64_smart(
            crate::object::codec::WHOLE_SECTION_GROUP,
            $col,
            &$buf,
            false,
        )?;
    };
    ($w:ident, $col:expr, $buf:ident, u32) => {
        $w.add_u64_iter_smart(
            crate::object::codec::WHOLE_SECTION_GROUP,
            $col,
            $buf.iter().map(|&v| u64::from(v)),
            false,
        )?;
    };
    ($w:ident, $col:expr, $buf:ident, str) => {
        $w.add_u64_iter_smart(
            crate::object::codec::WHOLE_SECTION_GROUP,
            $col,
            $buf.iter().map(|&v| u64::from(v)),
            false,
        )?;
    };
    ($w:ident, $col:expr, $buf:ident, u8) => {
        $w.add_u64_iter_smart(
            crate::object::codec::WHOLE_SECTION_GROUP,
            $col,
            $buf.iter().map(|&v| u64::from(v)),
            false,
        )?;
    };
    ($w:ident, $col:expr, $buf:ident, i8) => {
        $w.add_u64_iter_smart(
            crate::object::codec::WHOLE_SECTION_GROUP,
            $col,
            $buf.iter().map(|&v| u64::from(v)),
            false,
        )?;
    };
    ($w:ident, $col:expr, $buf:ident, bool) => {
        $w.add_u64_iter_smart(
            crate::object::codec::WHOLE_SECTION_GROUP,
            $col,
            $buf.iter().map(|&v| u64::from(v)),
            false,
        )?;
    };
    ($w:ident, $col:expr, $buf:ident, fixed_16) => {
        $w.add_column(
            crate::object::codec::WHOLE_SECTION_GROUP,
            $col,
            crate::object::codec::Coding::Bytes,
            crate::object::codec::NO_KEY_COLUMN,
            &$buf,
        )?;
    };
    ($w:ident, $col:expr, $buf:ident, f64) => {
        $w.add_column(
            crate::object::codec::WHOLE_SECTION_GROUP,
            $col,
            crate::object::codec::Coding::Bytes,
            crate::object::codec::NO_KEY_COLUMN,
            &$buf,
        )?;
    };
    ($w:ident, $col:expr, $buf:ident, f64_slice) => {
        $w.add_column(
            crate::object::codec::WHOLE_SECTION_GROUP,
            $col,
            crate::object::codec::Coding::Bytes,
            crate::object::codec::NO_KEY_COLUMN,
            &$buf,
        )?;
    };
    ($w:ident, $col:expr, $buf:ident, u64_slice) => {
        $w.add_column(
            crate::object::codec::WHOLE_SECTION_GROUP,
            $col,
            crate::object::codec::Coding::Bytes,
            crate::object::codec::NO_KEY_COLUMN,
            &$buf,
        )?;
    };
    ($w:ident, $col:expr, $buf:ident, kv_map) => {
        $w.add_column(
            crate::object::codec::WHOLE_SECTION_GROUP,
            $col,
            crate::object::codec::Coding::Bytes,
            crate::object::codec::NO_KEY_COLUMN,
            &$buf,
        )?;
    };
}

macro_rules! telem_col_read {
    ($page:ident, $n:ident, $budget:ident, $col:expr, $field:ident, i64_delta) => {
        let raw = $page
            .column(crate::object::codec::WHOLE_SECTION_GROUP, $col)?
            .decode_u64($n, Some($budget))?;
        let $field = super::decode_i64_deltas(&raw);
    };
    ($page:ident, $n:ident, $budget:ident, $col:expr, $field:ident, i64_rel_zz) => {
        let $field = $page
            .column(crate::object::codec::WHOLE_SECTION_GROUP, $col)?
            .decode_u64($n, Some($budget))?;
    };
    ($page:ident, $n:ident, $budget:ident, $col:expr, $field:ident, u64) => {
        let $field = $page
            .column(crate::object::codec::WHOLE_SECTION_GROUP, $col)?
            .decode_u64($n, Some($budget))?;
    };
    ($page:ident, $n:ident, $budget:ident, $col:expr, $field:ident, i32_zz) => {
        let $field = $page
            .column(crate::object::codec::WHOLE_SECTION_GROUP, $col)?
            .decode_u64($n, Some($budget))?;
    };
    ($page:ident, $n:ident, $budget:ident, $col:expr, $field:ident, u32) => {
        let $field = $page
            .column(crate::object::codec::WHOLE_SECTION_GROUP, $col)?
            .decode_u32($n, Some($budget))?;
    };
    ($page:ident, $n:ident, $budget:ident, $col:expr, $field:ident, str) => {
        let $field = $page
            .column(crate::object::codec::WHOLE_SECTION_GROUP, $col)?
            .decode_u32($n, Some($budget))?;
    };
    ($page:ident, $n:ident, $budget:ident, $col:expr, $field:ident, u8) => {
        let $field = $page
            .column(crate::object::codec::WHOLE_SECTION_GROUP, $col)?
            .decode_u8($n, Some($budget))?;
    };
    ($page:ident, $n:ident, $budget:ident, $col:expr, $field:ident, i8) => {
        let $field = $page
            .column(crate::object::codec::WHOLE_SECTION_GROUP, $col)?
            .decode_u8($n, Some($budget))?;
    };
    ($page:ident, $n:ident, $budget:ident, $col:expr, $field:ident, bool) => {
        let $field = $page
            .column(crate::object::codec::WHOLE_SECTION_GROUP, $col)?
            .decode_u8($n, Some($budget))?;
    };
    ($page:ident, $n:ident, $budget:ident, $col:expr, $field:ident, fixed_16) => {
        let $field = $page
            .column(crate::object::codec::WHOLE_SECTION_GROUP, $col)?
            .data;
        if $field.len() != $n.saturating_mul(16) {
            return Err(crate::object::ObjectError::Layout(
                "trace_id column byte length mismatch".into(),
            ));
        }
    };
    ($page:ident, $n:ident, $budget:ident, $col:expr, $field:ident, f64) => {
        let $field = $page
            .column(crate::object::codec::WHOLE_SECTION_GROUP, $col)?
            .data;
        if $field.len() != $n.saturating_mul(8) {
            return Err(crate::object::ObjectError::Layout(
                "f64 column byte length mismatch".into(),
            ));
        }
    };
    ($page:ident, $n:ident, $budget:ident, $col:expr, $field:ident, f64_slice) => {
        let mut $field = $page
            .column(crate::object::codec::WHOLE_SECTION_GROUP, $col)?
            .data;
    };
    ($page:ident, $n:ident, $budget:ident, $col:expr, $field:ident, u64_slice) => {
        let mut $field = $page
            .column(crate::object::codec::WHOLE_SECTION_GROUP, $col)?
            .data;
    };
    ($page:ident, $n:ident, $budget:ident, $col:expr, $field:ident, kv_map) => {
        let mut $field = $page
            .column(crate::object::codec::WHOLE_SECTION_GROUP, $col)?
            .data;
    };
}

macro_rules! telem_row_val {
    ($i:ident, $strs:ident, $budget:ident, $field:ident, i64_delta) => { $field[$i] };
    ($i:ident, $strs:ident, $budget:ident, $field:ident, i64_rel_zz($anchor:ident)) => {
        $anchor[$i].saturating_add(crate::object::codec::zigzag_decode($field[$i]))
    };
    ($i:ident, $strs:ident, $budget:ident, $field:ident, u64) => { $field[$i] };
    ($i:ident, $strs:ident, $budget:ident, $field:ident, u32) => { $field[$i] };
    ($i:ident, $strs:ident, $budget:ident, $field:ident, u8) => { $field[$i] };
    ($i:ident, $strs:ident, $budget:ident, $field:ident, i8) => { i8::from_le_bytes([$field[$i]]) };
    ($i:ident, $strs:ident, $budget:ident, $field:ident, bool) => { $field[$i] != 0 };
    ($i:ident, $strs:ident, $budget:ident, $field:ident, i32_zz) => {
        i32::try_from(crate::object::codec::zigzag_decode($field[$i]))
            .map_err(|_| crate::object::ObjectError::Layout("i32 column out of range".into()))?
    };
    ($i:ident, $strs:ident, $budget:ident, $field:ident, fixed_16) => {{
        let mut arr = [0_u8; 16];
        arr.copy_from_slice(&$field[$i * 16..($i + 1) * 16]);
        arr
    }};
    ($i:ident, $strs:ident, $budget:ident, $field:ident, f64) => {{
        let mut b = [0_u8; 8];
        b.copy_from_slice(&$field[$i * 8..($i + 1) * 8]);
        f64::from_le_bytes(b)
    }};
    ($i:ident, $strs:ident, $budget:ident, $field:ident, str) => {
        $strs.get($field[$i])?.to_owned()
    };
    ($i:ident, $strs:ident, $budget:ident, $field:ident, f64_slice) => {
        super::read_f64_slice(&mut $field, $budget)?
    };
    ($i:ident, $strs:ident, $budget:ident, $field:ident, u64_slice) => {
        super::read_u64_slice(&mut $field, $budget)?
    };
    ($i:ident, $strs:ident, $budget:ident, $field:ident, kv_map) => {
        super::read_kv_map(&mut $field, $strs, $budget)?
    };
}

pub(crate) use {
    count_idents, define_columnar_codec, define_soa_codec_item, soa_col_decode, soa_col_encode,
    soa_col_post_decode, soa_derived_decode, soa_new_writer, telem_base_ts, telem_buf_init,
    telem_buf_push, telem_col_read, telem_col_write, telem_row_val,
};
