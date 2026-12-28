//! [`Compiler`]: the front ends and the bytecode compiler, with no isolate.

use orbit_compiler::bytecode::UnlinkedChunk;
use orbit_hir::StackFloor;
use orbit_lua_syntax::ParseOptions;
use orbit_runtime::vm::CompileLimits;

use crate::chunk::Chunk;
use crate::error::{Error, ErrorKind};

/// The language of source text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Language {
    /// OrbitScript for a chunk named `@...orb`, Lua otherwise.
    #[default]
    Auto,
    Lua,
    OrbitScript,
}

/// Compiles source text to bytecode without an isolate, so it can run on
/// any thread (it is `Send` and `Sync`). Like the rest of the runtime it
/// reads no files: it takes the bytes the host read.
#[derive(Debug, Clone, Copy, Default)]
pub struct Compiler;

impl Compiler {
    /// Compile `src` as `language` ([`Language::Auto`] means Lua here,
    /// since there is no file name to go by). `chunk_name` is the name
    /// messages show (see [`Compiler::chunk_id`]).
    pub fn compile(
        &self,
        src: &[u8],
        chunk_name: &str,
        language: Language,
    ) -> Result<UnlinkedChunk, SyntaxError> {
        self.compile_within(src, chunk_name, language, None)
    }

    /// [`Compiler::compile`] for an isolate, with its hash seed and what is
    /// left of its native stack budget (`None`: a random seed and no
    /// budget, only the parsers' limit of 200 levels).
    pub(crate) fn compile_within(
        &self,
        src: &[u8],
        chunk_name: &str,
        language: Language,
        limits: Option<CompileLimits>,
    ) -> Result<UnlinkedChunk, SyntaxError> {
        let hash_seed = limits.map(|l| l.hash_seed);
        let stack_floor = limits.map_or(StackFloor::NONE, |l| StackFloor::at(l.stack_floor));
        match language {
            Language::Auto | Language::Lua => {
                let options = ParseOptions {
                    hash_seed,
                    stack_floor,
                    ..ParseOptions::default()
                };
                self.compile_lua(src, chunk_name, &options)
            }
            Language::OrbitScript => {
                let options = orbit_orb_syntax::ParseOptions {
                    hash_seed,
                    stack_floor,
                    ..orbit_orb_syntax::ParseOptions::default()
                };
                self.compile_orbitscript(src, chunk_name, &options)
            }
        }
    }

    /// Compile a chunk's source text, picking the language from its name
    /// when it is [`Language::Auto`].
    pub fn compile_chunk(&self, chunk: &Chunk<'_>) -> Result<UnlinkedChunk, SyntaxError> {
        let mut c = self.compile(
            chunk.bytes,
            &Compiler::chunk_id(chunk.source()),
            chunk.resolved_language(),
        )?;
        c.source = chunk.source().into();
        Ok(c)
    }

    /// Parse, lower, analyse and compile Lua source.
    pub fn compile_lua(
        &self,
        src: &[u8],
        chunk_name: &str,
        options: &ParseOptions,
    ) -> Result<UnlinkedChunk, SyntaxError> {
        let hir = orbit_lua_syntax::to_hir(chunk_name, src, options)
            .map_err(|d| SyntaxError(d.to_message(chunk_name)))?;
        compile_hir(&hir, options.stack_floor)
    }

    /// Parse, lower, analyse and compile OrbitScript source.
    pub fn compile_orbitscript(
        &self,
        src: &[u8],
        chunk_name: &str,
        options: &orbit_orb_syntax::ParseOptions,
    ) -> Result<UnlinkedChunk, SyntaxError> {
        let hir = orbit_orb_syntax::to_hir(chunk_name, src, options)
            .map_err(|d| SyntaxError(d.to_message(chunk_name)))?;
        compile_hir(&hir, options.stack_floor)
    }

    /// The name messages show for a chunk whose source name is `source`
    /// (Lua's `short_src`): `@file` shows the file, `=name` the name, and
    /// anything else is quoted source text.
    pub fn chunk_id(source: &[u8]) -> String {
        orbit_runtime::stdlib::chunk_id(source)
    }

    /// Whether a source name names an OrbitScript file (`@path.orb`).
    pub fn is_orbitscript_name(source: &[u8]) -> bool {
        orbit_runtime::stdlib::is_orbitscript_file(source)
    }
}

/// A compile error: `chunk:line: message`. Unlike [`Error`] it holds no
/// script value, so it can be sent between threads with the compiler.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyntaxError(pub String);

impl std::fmt::Display for SyntaxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SyntaxError {}

impl From<SyntaxError> for Error {
    fn from(e: SyntaxError) -> Error {
        Error::new(ErrorKind::Syntax, e.0)
    }
}

/// Compile analysed HIR from either front end.
fn compile_hir(
    hir: &orbit_hir::Chunk,
    stack_floor: StackFloor,
) -> Result<UnlinkedChunk, SyntaxError> {
    let chunk =
        orbit_compiler::compile_within(hir, stack_floor).map_err(|e| SyntaxError(e.to_string()))?;
    // Debug builds check the compiler against the binary-chunk verifier, so
    // every test that compiles Lua keeps the two in agreement.
    #[cfg(debug_assertions)]
    if let Err(e) = orbit_compiler::bytecode::verify::verify(
        &chunk,
        orbit_compiler::bytecode::verify::Level::Full,
    ) {
        panic!("compiler output fails verification: {e}");
    }
    Ok(chunk)
}

/// The compiler `load` uses for Lua source ([`orbit_runtime::vm::CompileFn`]).
pub(crate) fn compile_lua(
    src: &[u8],
    chunk_name: &str,
    limits: CompileLimits,
) -> Result<UnlinkedChunk, String> {
    Compiler
        .compile_within(src, chunk_name, Language::Lua, Some(limits))
        .map_err(|e| e.to_string())
}

/// The compiler `load` uses for `.orb` files.
pub(crate) fn compile_orb(
    src: &[u8],
    chunk_name: &str,
    limits: CompileLimits,
) -> Result<UnlinkedChunk, String> {
    Compiler
        .compile_within(src, chunk_name, Language::OrbitScript, Some(limits))
        .map_err(|e| e.to_string())
}
