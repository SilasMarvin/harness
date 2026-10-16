use harness_codemode::Vm;
use harness_codemode::VmLimits;
use wasm_encoder::CodeSection;
use wasm_encoder::EntityType;
use wasm_encoder::ExportKind;
use wasm_encoder::ExportSection;
use wasm_encoder::Function;
use wasm_encoder::FunctionSection;
use wasm_encoder::ImportSection;
use wasm_encoder::Instruction;
use wasm_encoder::MemorySection;
use wasm_encoder::MemoryType;
use wasm_encoder::Module;
use wasm_encoder::StartSection;
use wasm_encoder::TypeSection;
use wasm_encoder::ValType;

struct Guest {
    run_export: Option<(&'static str, u32)>,
    memory: Option<MemoryType>,
    imports: Vec<(&'static str, &'static str, u32)>,
}

impl Default for Guest {
    fn default() -> Self {
        Self {
            run_export: Some(("run_v3", 2)),
            memory: Some(MemoryType {
                minimum: 1,
                maximum: Some(1),
                memory64: false,
                shared: false,
                page_size_log2: None,
            }),
            imports: Vec::new(),
        }
    }
}

impl Guest {
    fn bytes(self) -> Vec<u8> {
        let mut module = Module::new();
        let mut types = TypeSection::new();
        types.ty().function([ValType::I32], [ValType::I32]);
        types.ty().function([ValType::I32; 2], []);
        types.ty().function([ValType::I32; 3], [ValType::I64]);
        types.ty().function([], []);
        types.ty().function([], [ValType::F64]);
        types.ty().function([ValType::I32; 4], [ValType::I32]);
        types.ty().function([ValType::I32; 2], [ValType::I32]);
        types.ty().function([ValType::I32; 3], [ValType::I32]);
        module.section(&types);

        let offset = self.imports.len() as u32;
        let mut imports = ImportSection::new();
        for (namespace, name, ty) in self.imports {
            imports.import(namespace, name, EntityType::Function(ty));
        }
        module.section(&imports);
        let mut functions = FunctionSection::new();
        for ty in 0..4 {
            functions.function(ty);
        }
        module.section(&functions);
        if let Some(memory) = self.memory {
            module.section(MemorySection::new().memory(memory));
        }
        let mut exports = ExportSection::new();
        exports.export("allocate", ExportKind::Func, offset);
        exports.export("release", ExportKind::Func, offset + 1);
        if let Some((name, index)) = self.run_export {
            exports.export(name, ExportKind::Func, offset + index);
        }
        if self.memory.is_some() {
            exports.export("memory", ExportKind::Memory, 0);
        }
        module.section(&exports);
        module.section(&StartSection { function_index: offset + 3 });
        let mut code = CodeSection::new();
        for _ in 0..4 {
            let mut function = Function::new([]);
            function.instruction(&Instruction::Unreachable).instruction(&Instruction::End);
            code.function(&function);
        }
        module.section(&code);
        module.finish()
    }

    fn rejection(self) -> String {
        format!(
            "{:#}",
            Vm::from_guest(&self.bytes(), VmLimits::default())
                .err()
                .expect("guest should be rejected")
        )
    }
}

#[test]
fn setup_validates_without_running_guest_start() {
    Vm::from_guest(&Guest::default().bytes(), VmLimits::default()).unwrap();
    let guest = Guest {
        imports: vec![
            ("env", "__rquickjs_host_now_us", 4),
            ("harness", "tool_start", 5),
            ("harness", "tool_resume", 6),
            ("harness", "tool_next", 6),
            ("harness", "emit", 7),
        ],
        ..Default::default()
    };
    Vm::from_guest(&guest.bytes(), VmLimits::default()).unwrap();
}

#[test]
fn setup_rejects_missing_stale_or_mistyped_entrypoint() {
    for run_export in [None, Some(("run", 2)), Some(("run_v1", 2)), Some(("run_v3", 0))] {
        let error = Guest { run_export, ..Default::default() }.rejection();
        assert!(error.contains("run_v3"), "{error}");
    }
}

#[test]
fn setup_requires_exported_unshared_32_bit_memory() {
    let memory = Guest::default().memory.unwrap();
    for memory in [
        None,
        Some(MemoryType { memory64: true, ..memory }),
        Some(MemoryType { shared: true, ..memory }),
    ] {
        let error = Guest { memory, ..Default::default() }.rejection();
        assert!(error.contains("memory") || error.contains("shared"), "{error}");
    }
}

#[test]
fn setup_rejects_unknown_or_mistyped_imports() {
    for import in [
        ("other", "tool_start", 5),
        ("harness", "unknown", 5),
        ("env", "__rquickjs_host_now_us", 3),
        ("harness", "tool_start", 2),
        ("harness", "tool_next", 1),
        ("harness", "tool_resume", 1),
        ("harness", "emit", 5),
    ] {
        let error = Guest { imports: vec![import], ..Default::default() }.rejection();
        assert!(error.contains(import.1), "{error}");
    }
}
