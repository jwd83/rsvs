use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

use crate::expr::Expr;

#[derive(Debug, Clone, Copy)]
pub struct BusInfo {
    pub msb: i32,
    pub lsb: i32,
    pub width: u32,
}

impl BusInfo {
    pub fn single_bit() -> Self {
        Self {
            msb: 0,
            lsb: 0,
            width: 1,
        }
    }
}

#[derive(Debug, Clone)]
pub struct SliceAssignment {
    pub signal: String,
    pub msb: i32,
    pub lsb: i32,
    pub expression: Expr,
}

#[derive(Debug, Clone)]
pub struct ConcatAssignment {
    pub targets: Vec<String>,
    pub expression: Expr,
}

#[derive(Debug, Clone)]
pub struct Instantiation {
    pub module_type: String,
    pub instance_name: String,
    pub connections: BTreeMap<String, String>,
}

#[derive(Debug, Clone)]
pub struct MemoryDecl {
    pub word_msb: i32,
    pub word_lsb: i32,
    pub word_width: u32,
    pub index_msb: i32,
    pub index_lsb: i32,
    pub depth: usize,
}

#[derive(Debug, Clone)]
pub struct ModuleInfo {
    pub name: String,
    pub inputs: Vec<String>,
    pub outputs: Vec<String>,
    pub assignments: BTreeMap<String, Expr>,
    pub slice_assignments: Vec<SliceAssignment>,
    pub concat_assignments: Vec<ConcatAssignment>,
    pub instantiations: Vec<Instantiation>,
    pub sequential_blocks: Vec<SequentialBlock>,
    pub clock_signals: Vec<String>,
    pub bus_info: HashMap<String, BusInfo>,
    pub memory_arrays: HashMap<String, MemoryDecl>,
    pub file_path: PathBuf,
}

#[derive(Debug, Clone)]
pub struct SequentialBlock {
    pub clock: String,
    pub edge: ClockEdge,
    pub statement: Stmt,
    pub order: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClockEdge {
    Posedge,
    Negedge,
}

#[derive(Debug, Clone)]
pub enum Stmt {
    Empty,
    Block(Vec<Stmt>),
    If {
        condition: Expr,
        then_stmt: Box<Stmt>,
        else_stmt: Option<Box<Stmt>>,
    },
    Case {
        expression: Expr,
        items: Vec<CaseItem>,
        default_stmt: Option<Box<Stmt>>,
    },
    Assign {
        blocking: bool,
        target: AssignTarget,
        expression: Expr,
    },
    Raw,
}

#[derive(Debug, Clone)]
pub struct CaseItem {
    pub labels: Vec<Expr>,
    pub statement: Stmt,
}

#[derive(Debug, Clone)]
pub enum AssignTarget {
    Signal { signal: String },
    Bit { signal: String, index: u32 },
    Slice { signal: String, msb: i32, lsb: i32 },
    Memory { memory: String, index: Expr },
    IndexedSignal { signal: String, index: Expr },
}

#[derive(Debug, Clone)]
pub struct MemoryBinding {
    pub mem_type: String,
    pub module: String,
    pub instance: String,
    pub memory: String,
    pub file: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryAccess {
    Rom,
    Ram,
}

impl MemoryAccess {
    pub fn from_str(s: &str) -> Self {
        if s.eq_ignore_ascii_case("rom") {
            Self::Rom
        } else {
            Self::Ram
        }
    }
}
