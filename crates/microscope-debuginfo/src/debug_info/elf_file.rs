//! Compatibility re-export of [`super::pread_file`].

pub use super::pread_file::*;

#[cfg(test)]
mod tests {
    use std::path::Path;

    use object::ReadCacheOps;

    use super::*;

    #[test]
    fn streaming_digest_matches_oneshot_and_pread_parses_elf() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join("build/test-programs/profile-stacks-gcc-o0");
        let bytes = std::fs::read(&path).expect("fixture");
        let (file, len) = open_checked(&path).expect("open");
        assert_eq!(len, bytes.len() as u64);

        let expected = twox_hash::XxHash3_128::oneshot(&bytes).to_le_bytes();
        let actual = streaming_digest(&file, len).expect("digest");
        assert_eq!(actual, expected);

        let cache = read_cache(&file, len);
        let parsed_file = object::File::parse(&cache).expect("pread elf");
        let parsed_bytes = object::File::parse(bytes.as_slice()).expect("bytes elf");
        assert_eq!(
            object::Object::architecture(&parsed_file),
            object::Object::architecture(&parsed_bytes)
        );
        assert_eq!(
            object::Object::build_id(&parsed_file).ok(),
            object::Object::build_id(&parsed_bytes).ok()
        );
    }

    #[test]
    fn a_symbol_scan_reads_each_string_table_once() {
        struct Counting<'a>(PreadStream<'a>, &'a std::cell::Cell<usize>);

        impl ReadCacheOps for Counting<'_> {
            fn len(&mut self) -> Result<u64, ()> {
                self.0.len()
            }

            fn seek(&mut self, pos: u64) -> Result<u64, ()> {
                self.0.seek(pos)
            }

            fn read(&mut self, buf: &mut [u8]) -> Result<usize, ()> {
                self.1.set(self.1.get() + 1);
                self.0.read(buf)
            }

            fn read_exact(&mut self, buf: &mut [u8]) -> Result<(), ()> {
                self.1.set(self.1.get() + 1);
                self.0.read_exact(buf)
            }
        }

        use object::{Object as _, ObjectSymbol as _};

        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join("build/test-programs/containers-rust-o2");
        let bytes = std::fs::read(&path).expect("fixture");
        let in_memory = object::File::parse(bytes.as_slice()).expect("bytes elf");
        let expected: Vec<_> = in_memory
            .symbols()
            .chain(in_memory.dynamic_symbols())
            .map(|symbol| symbol.name_bytes().ok())
            .collect();
        assert!(expected.len() > 1000, "{} symbols", expected.len());

        let (file, len) = open_checked(&path).expect("open");
        let reads = std::cell::Cell::new(0);
        let reader = SymbolReader::new(Counting(PreadStream::new(&file, len), &reads));
        let parsed = object::File::parse(&reader).expect("pread elf");
        let names: Vec<_> = parsed
            .symbols()
            .chain(parsed.dynamic_symbols())
            .map(|symbol| symbol.name_bytes().ok())
            .collect();

        assert_eq!(names, expected);
        assert!(reads.get() < 32, "{} reads", reads.get());
    }
}
