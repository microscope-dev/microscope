//! Sandboxed `wasmi` execution for `microscope_visual_v1` modules.

use wasmi::{Config, Engine, Linker, Module, Store, StoreLimits, StoreLimitsBuilder};

use crate::{
    Answer, DEFAULT_FUEL, Error, MAX_MEMORY_BYTES, MAX_MODULE_BYTES, MAX_TEXT, decode_answer,
    visualizer_names,
};

pub struct VisualEngine {
    engine: Engine,
}

impl Default for VisualEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl VisualEngine {
    #[must_use]
    pub fn new() -> Self {
        let mut config = Config::default();
        config.consume_fuel(true);
        config.compilation_mode(wasmi::CompilationMode::LazyTranslation);
        Self {
            engine: Engine::new(&config),
        }
    }

    pub fn compile(&self, wasm: &[u8]) -> Result<CompiledVisualModule, Error> {
        if wasm.len() > MAX_MODULE_BYTES {
            return Err(Error::Module(format!(
                "module is {} bytes, past the {MAX_MODULE_BYTES}-byte limit",
                wasm.len()
            )));
        }
        let names = visualizer_names(wasm)?;
        let module = Module::new(&self.engine, wasm)
            .map_err(|e| Error::Module(format!("invalid Wasm module: {e}")))?;

        if module.imports().next().is_some() {
            return Err(Error::Module(
                "a visualizer must not import any host functions".to_owned(),
            ));
        }

        let has_export = |target: &str| module.exports().any(|export| export.name() == target);
        for required in ["memory", "reserve", "draw"] {
            if !has_export(required) {
                return Err(Error::Module(format!(
                    "visualizer module is missing required export `{required}`"
                )));
            }
        }

        Ok(CompiledVisualModule {
            engine: self.engine.clone(),
            module,
            names,
        })
    }
}

#[derive(Clone)]
pub struct CompiledVisualModule {
    engine: Engine,
    module: Module,
    names: Vec<String>,
}

impl CompiledVisualModule {
    #[must_use]
    pub fn names(&self) -> &[String] {
        &self.names
    }

    #[must_use]
    pub fn index_of(&self, name: &str) -> Option<u32> {
        self.names
            .iter()
            .position(|n| n == name)
            .and_then(|i| u32::try_from(i).ok())
    }

    /// Runs visualizer `which` in a fresh `wasmi` instance and returns the raw
    /// answer bytes before decoding.
    pub fn draw_raw(&self, which: u32, input: &[u8], fuel: u64) -> Result<Vec<u8>, Error> {
        if usize::try_from(which).map_or(true, |i| i >= self.names.len()) {
            return Err(Error::Runtime(format!(
                "visualizer index {which} out of range (0..{})",
                self.names.len()
            )));
        }
        let input_len = u32::try_from(input.len())
            .map_err(|_| Error::Runtime("input exceeds 4 GiB".to_owned()))?;

        let mut store: Store<StoreLimits> = Store::new(
            &self.engine,
            StoreLimitsBuilder::new()
                .memory_size(MAX_MEMORY_BYTES)
                .build(),
        );
        store.limiter(|limits| limits);
        store
            .set_fuel(fuel)
            .map_err(|e| Error::Runtime(format!("set fuel: {e}")))?;

        let instance = Linker::new(&self.engine)
            .instantiate_and_start(&mut store, &self.module)
            .map_err(|e| Error::Runtime(format!("instantiate: {e}")))?;

        let memory = instance
            .get_memory(&store, "memory")
            .ok_or_else(|| Error::Runtime("missing `memory` export".to_owned()))?;
        let reserve = instance
            .get_typed_func::<u32, u32>(&store, "reserve")
            .map_err(|e| Error::Runtime(format!("invalid `reserve` export: {e}")))?;
        let draw = instance
            .get_typed_func::<u32, u64>(&store, "draw")
            .map_err(|e| Error::Runtime(format!("invalid `draw` export: {e}")))?;

        let ptr = reserve
            .call(&mut store, input_len)
            .map_err(|e| Error::Runtime(format!("reserve trapped: {e}")))?;
        memory
            .write(&mut store, ptr as usize, input)
            .map_err(|e| Error::Runtime(format!("write input: {e}")))?;

        let packed = match draw.call(&mut store, which) {
            Ok(packed) => packed,
            Err(trap) => {
                if let Some(msg) = read_last_panic(instance, memory, &mut store) {
                    return Err(Error::Runtime(msg));
                }
                return Err(Error::Runtime(format!("draw trapped: {trap}")));
            }
        };

        let out_ptr = (packed >> 32) as usize;
        let out_len = (packed & 0xffff_ffff) as usize;
        let end = out_ptr
            .checked_add(out_len)
            .ok_or_else(|| Error::Runtime("answer slice overflows address space".to_owned()))?;
        let slice = memory
            .data(&store)
            .get(out_ptr..end)
            .ok_or_else(|| Error::Runtime("answer slice lies outside guest memory".to_owned()))?;
        Ok(slice.to_vec())
    }

    /// Runs visualizer `which` with the default fuel budget and decodes and
    /// validates the answer.
    pub fn draw(
        &self,
        which: u32,
        input: &[u8],
        row_count: Option<usize>,
    ) -> Result<Answer, Error> {
        let raw = self.draw_raw(which, input, DEFAULT_FUEL)?;
        decode_answer(&raw, row_count)
    }
}

fn read_last_panic(
    instance: wasmi::Instance,
    memory: wasmi::Memory,
    store: &mut Store<StoreLimits>,
) -> Option<String> {
    let func = instance
        .get_typed_func::<(), u64>(&*store, "last_panic")
        .ok()?;
    let _ = store.set_fuel(1_000_000);
    let packed = func.call(&mut *store, ()).ok()?;
    let ptr = (packed >> 32) as usize;
    let len = ((packed & 0xffff_ffff) as usize).min(MAX_TEXT);
    if len == 0 {
        return None;
    }
    let end = ptr.checked_add(len)?;
    let bytes = memory.data(&*store).get(ptr..end)?;
    let text = String::from_utf8_lossy(bytes).trim().to_owned();
    (!text.is_empty()).then_some(text)
}
