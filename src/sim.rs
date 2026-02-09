use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use anyhow::{Context, Result, anyhow, bail};
use once_cell::sync::Lazy;
use regex::Regex;

use crate::expr::{EvalContext, Expr};
use crate::model::{
    AssignTarget, BusInfo, ClockEdge, MemoryAccess, MemoryBinding, ModuleInfo, Stmt,
};
use crate::parser::{SystemVerilogParser, find_module_file};

static RE_CONN_SLICE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"^\s*(\w+)\[(\d+)\s*:\s*(\d+)\]\s*$").unwrap());
static RE_CONN_BIT: Lazy<Regex> = Lazy::new(|| Regex::new(r"^\s*(\w+)\[(\d+)\]\s*$").unwrap());

pub struct SharedContext {
    parser: SystemVerilogParser,
    cache: RefCell<HashMap<String, ModuleInfo>>,
    memory_bindings: RefCell<Vec<MemoryBinding>>,
}

impl SharedContext {
    pub fn new() -> Self {
        Self {
            parser: SystemVerilogParser,
            cache: RefCell::new(HashMap::new()),
            memory_bindings: RefCell::new(Vec::new()),
        }
    }

    pub fn set_memory_bindings(&self, bindings: Vec<MemoryBinding>) {
        *self.memory_bindings.borrow_mut() = bindings;
    }

    pub fn memory_bindings(&self) -> Vec<MemoryBinding> {
        self.memory_bindings.borrow().clone()
    }

    pub fn load_module_from_path(&self, path: &Path) -> Result<ModuleInfo> {
        let info = self.parser.parse_file(path)?;
        self.cache
            .borrow_mut()
            .insert(info.name.clone(), info.clone());
        Ok(info)
    }

    pub fn load_module_by_name(
        &self,
        module_name: &str,
        requester_dir: &Path,
    ) -> Result<ModuleInfo> {
        if let Some(cached) = self.cache.borrow().get(module_name).cloned() {
            return Ok(cached);
        }

        let module_file = find_module_file(module_name, requester_dir).ok_or_else(|| {
            anyhow!(
                "module file not found for '{module_name}' near {}",
                requester_dir.display()
            )
        })?;

        let info = self
            .parser
            .parse_file(&module_file)
            .with_context(|| format!("failed to parse module {}", module_file.display()))?;
        self.cache
            .borrow_mut()
            .insert(info.name.clone(), info.clone());
        Ok(info)
    }

    pub fn module_has_sequential(&self, module_name: &str, requester_dir: &Path) -> Result<bool> {
        let mut visited = HashSet::new();
        self.module_has_sequential_inner(module_name, requester_dir, &mut visited)
    }

    fn module_has_sequential_inner(
        &self,
        module_name: &str,
        requester_dir: &Path,
        visited: &mut HashSet<String>,
    ) -> Result<bool> {
        if !visited.insert(module_name.to_string()) {
            return Ok(false);
        }

        let info = self.load_module_by_name(module_name, requester_dir)?;
        if !info.sequential_blocks.is_empty() || !info.clock_signals.is_empty() {
            return Ok(true);
        }

        let dir = info
            .file_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));

        for inst in &info.instantiations {
            if self.module_has_sequential_inner(&inst.module_type, &dir, visited)? {
                return Ok(true);
            }
        }

        Ok(false)
    }
}

#[derive(Clone)]
struct RomPrimitive {
    addr_port: String,
    data_port: String,
    data: Vec<u64>,
}

pub struct RuntimeModule {
    info: ModuleInfo,
    shared: Rc<SharedContext>,
    instance_path: String,
    module_dir: PathBuf,

    memory_state: HashMap<String, Vec<u64>>,
    memory_access: HashMap<String, MemoryAccess>,

    instance_runtimes: HashMap<String, Box<RuntimeModule>>,

    state_signals: HashSet<String>,
    state: HashMap<String, u64>,

    rom_primitive: Option<RomPrimitive>,
}

impl RuntimeModule {
    pub fn new(info: ModuleInfo, shared: Rc<SharedContext>, instance_path: String) -> Result<Self> {
        let module_dir = info
            .file_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));

        let mut this = Self {
            info,
            shared,
            instance_path,
            module_dir,
            memory_state: HashMap::new(),
            memory_access: HashMap::new(),
            instance_runtimes: HashMap::new(),
            state_signals: HashSet::new(),
            state: HashMap::new(),
            rom_primitive: None,
        };

        this.initialize_memory_state()?;
        this.state_signals = this.collect_state_signals();
        this.reset_state()?;
        this.initialize_rom_primitive()?;

        Ok(this)
    }

    pub fn info(&self) -> &ModuleInfo {
        &self.info
    }

    pub fn is_directly_sequential(&self) -> bool {
        !self.info.sequential_blocks.is_empty() || !self.info.clock_signals.is_empty()
    }

    pub fn evaluate(
        &mut self,
        input_values: &HashMap<String, u64>,
        advance_seq_instances: bool,
    ) -> Result<HashMap<String, u64>> {
        if let Some(rom) = &self.rom_primitive {
            let addr = *input_values.get(&rom.addr_port).unwrap_or(&0);
            let idx = if rom.data.is_empty() {
                0
            } else {
                (addr as usize) % rom.data.len()
            };
            let mut out = HashMap::new();
            out.insert(rom.data_port.clone(), *rom.data.get(idx).unwrap_or(&0));
            return Ok(out);
        }

        let mut signal_values = input_values.clone();
        for (name, value) in input_values {
            if let Some(bus) = self.info.bus_info.get(name) {
                if bus.width > 1 {
                    expand_bus_to_bits(name, *value, bus, &mut signal_values);
                }
            }
        }

        for idx in 0..self.info.instantiations.len() {
            let inst = self.info.instantiations[idx].clone();
            self.evaluate_instantiation(&inst, &mut signal_values, advance_seq_instances)?;
        }

        let max_iterations = self.info.assignments.len() + 10;
        for _ in 0..max_iterations {
            let mut changed = false;
            for (signal_name, expr) in &self.info.assignments {
                let new_value = self.eval_expr_u64(expr, &signal_values, Some(signal_name));
                let old = signal_values.get(signal_name).copied();
                if old != Some(new_value) {
                    signal_values.insert(signal_name.clone(), new_value);
                    changed = true;
                    if let Some(bus) = self.info.bus_info.get(signal_name) {
                        if bus.width > 1 {
                            expand_bus_to_bits(signal_name, new_value, bus, &mut signal_values);
                        }
                    }
                }
            }
            if !changed {
                break;
            }
        }

        for slice_assign in &self.info.slice_assignments {
            let expr_w = (slice_assign.msb - slice_assign.lsb).unsigned_abs() + 1;
            let slice_val = self.eval_expr_u64(&slice_assign.expression, &signal_values, None)
                & bitmask_u64(expr_w);

            let current = signal_values
                .get(&slice_assign.signal)
                .copied()
                .unwrap_or(0);
            let width = (slice_assign.msb - slice_assign.lsb).unsigned_abs() + 1;
            let shift = slice_assign.msb.min(slice_assign.lsb) as u32;
            let mask = bitmask_u64(width);
            let updated = (current & !(mask << shift)) | ((slice_val & mask) << shift);
            signal_values.insert(slice_assign.signal.clone(), updated);

            if let Some(bus) = self.info.bus_info.get(&slice_assign.signal) {
                if bus.width > 1 {
                    expand_bus_to_bits(&slice_assign.signal, updated, bus, &mut signal_values);
                }
            }
        }

        for concat_assign in &self.info.concat_assignments {
            let combined = self.eval_expr_u64(&concat_assign.expression, &signal_values, None);
            let mut target_widths = Vec::new();
            for t in &concat_assign.targets {
                let width = self.info.bus_info.get(t).map(|b| b.width).unwrap_or(1);
                target_widths.push(width);
            }

            let mut current = combined;
            for (i, target) in concat_assign.targets.iter().rev().enumerate() {
                let width = target_widths[target_widths.len() - 1 - i];
                let mask = bitmask_u64(width);
                let target_value = current & mask;
                current >>= width;

                signal_values.insert(target.clone(), target_value);
                if let Some(bus) = self.info.bus_info.get(target) {
                    if bus.width > 1 {
                        expand_bus_to_bits(target, target_value, bus, &mut signal_values);
                    }
                }
            }
        }

        let mut outputs = HashMap::new();
        for out in &self.info.outputs {
            if let Some(v) = signal_values.get(out).copied() {
                outputs.insert(out.clone(), v);
                continue;
            }

            if let Some(bus) = self.info.bus_info.get(out) {
                if bus.width > 1 {
                    let v = collect_bus_from_bits(out, bus, &signal_values);
                    outputs.insert(out.clone(), v);
                    continue;
                }
            }

            outputs.insert(out.clone(), 0);
        }

        Ok(outputs)
    }

    pub fn evaluate_cycle(
        &mut self,
        input_values: &HashMap<String, u64>,
    ) -> Result<HashMap<String, u64>> {
        let mut current_signals = self.state.clone();
        for (k, v) in input_values {
            current_signals.insert(k.clone(), *v);
        }
        self.expand_known_buses(&mut current_signals);

        let comb_outputs = self.evaluate(&current_signals, true)?;

        let mut snapshot = current_signals.clone();
        snapshot.extend(comb_outputs.clone());
        self.expand_known_buses(&mut snapshot);

        let mut blocking_updates = HashMap::<String, u64>::new();
        let mut nonblocking_updates = HashMap::<String, u64>::new();
        let mut blocking_mem_updates = HashMap::<(String, usize), u64>::new();
        let mut nonblocking_mem_updates = HashMap::<(String, usize), u64>::new();

        let sequential_blocks = self.info.sequential_blocks.clone();
        for block in &sequential_blocks {
            if !self.clock_edge_active(block.edge, &block.clock, input_values) {
                continue;
            }
            let mut local = snapshot.clone();
            self.execute_statement(
                &block.statement,
                &mut local,
                &mut blocking_updates,
                &mut nonblocking_updates,
                &mut blocking_mem_updates,
                &mut nonblocking_mem_updates,
            )?;
        }

        let mut next_state = self.state.clone();
        self.commit_updates(&mut next_state, &blocking_updates);
        self.commit_memory_updates(&blocking_mem_updates);
        self.commit_updates(&mut next_state, &nonblocking_updates);
        self.commit_memory_updates(&nonblocking_mem_updates);
        self.state = next_state;

        let mut post_signals = self.state.clone();
        for (k, v) in input_values {
            post_signals.insert(k.clone(), *v);
        }
        self.expand_known_buses(&mut post_signals);
        let post_outputs = self.evaluate(&post_signals, false)?;

        let mut out = HashMap::new();
        for output in &self.info.outputs {
            if let Some(v) = post_outputs.get(output).copied() {
                out.insert(output.clone(), v);
            } else if let Some(v) = self.state.get(output).copied() {
                out.insert(output.clone(), v);
            } else if let Some(bus) = self.info.bus_info.get(output) {
                if bus.width > 1 {
                    out.insert(
                        output.clone(),
                        collect_bus_from_bits(output, bus, &post_signals),
                    );
                } else {
                    out.insert(output.clone(), 0);
                }
            } else {
                out.insert(output.clone(), 0);
            }
        }

        Ok(out)
    }

    pub fn peek_outputs(
        &mut self,
        input_values: &HashMap<String, u64>,
    ) -> Result<HashMap<String, u64>> {
        let mut signals = self.state.clone();
        signals.extend(input_values.clone());
        self.expand_known_buses(&mut signals);
        let comb_outputs = self.evaluate(&signals, false)?;

        let mut out = HashMap::new();
        for output in &self.info.outputs {
            if let Some(v) = comb_outputs.get(output).copied() {
                out.insert(output.clone(), v);
            } else if let Some(v) = self.state.get(output).copied() {
                out.insert(output.clone(), v);
            } else {
                out.insert(output.clone(), 0);
            }
        }

        Ok(out)
    }

    pub fn reset_state(&mut self) -> Result<()> {
        self.state.clear();
        for signal in &self.state_signals {
            self.state.insert(signal.clone(), 0);
        }
        self.initialize_memory_state()?;
        for runtime in self.instance_runtimes.values_mut() {
            runtime.reset_state()?;
        }
        Ok(())
    }

    pub fn count_nand_gates(&self) -> Result<u64> {
        let mut visited = HashSet::new();
        self.count_nand_recursive(&self.info.name, &self.module_dir, &mut visited)
    }

    fn count_nand_recursive(
        &self,
        module_name: &str,
        requester_dir: &Path,
        visited: &mut HashSet<String>,
    ) -> Result<u64> {
        if !visited.insert(module_name.to_string()) {
            return Ok(0);
        }
        if module_name == "nand_gate" {
            return Ok(1);
        }

        let info = if module_name == self.info.name {
            self.info.clone()
        } else {
            self.shared
                .load_module_by_name(module_name, requester_dir)?
        };

        let dir = info
            .file_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));

        let mut total = 0;
        for inst in &info.instantiations {
            total += self.count_nand_recursive(&inst.module_type, &dir, &mut visited.clone())?;
        }

        Ok(total)
    }

    fn initialize_rom_primitive(&mut self) -> Result<()> {
        if !self.info.name.starts_with("rom_") {
            return Ok(());
        }
        if self.info.inputs.is_empty() || self.info.outputs.is_empty() {
            return Ok(());
        }

        let rom_name = self.info.name.trim_start_matches("rom_");
        let data_file = format!("{rom_name}.txt");
        let addr_port = self.info.inputs[0].clone();
        let data_port = self.info.outputs[0].clone();

        let addr_width = self
            .info
            .bus_info
            .get(&addr_port)
            .map(|b| b.width)
            .unwrap_or(1);
        let data_width = self
            .info
            .bus_info
            .get(&data_port)
            .map(|b| b.width)
            .unwrap_or(1);
        let depth = 1usize << addr_width.min(20);

        let search_dirs = vec![
            self.module_dir.clone(),
            self.module_dir.join("roms"),
            PathBuf::from("roms"),
        ];

        let file_path = search_dirs
            .iter()
            .map(|d| d.join(&data_file))
            .find(|p| p.exists())
            .ok_or_else(|| {
                anyhow!(
                    "ROM data file '{}' not found for module '{}'",
                    data_file,
                    self.info.name
                )
            })?;

        let data = load_memory_txt_file(&file_path, data_width, depth)?;
        self.rom_primitive = Some(RomPrimitive {
            addr_port,
            data_port,
            data,
        });

        Ok(())
    }

    fn initialize_memory_state(&mut self) -> Result<()> {
        self.memory_state.clear();
        self.memory_access.clear();

        for (mem_name, decl) in &self.info.memory_arrays {
            self.memory_state
                .insert(mem_name.clone(), vec![0; decl.depth]);
            self.memory_access
                .insert(mem_name.clone(), MemoryAccess::Ram);
        }

        let bindings = self.shared.memory_bindings();
        self.apply_memory_bindings(&bindings)
    }

    fn apply_memory_bindings(&mut self, bindings: &[MemoryBinding]) -> Result<()> {
        for binding in bindings {
            if !binding.module.is_empty() && binding.module != self.info.name {
                continue;
            }
            if !binding.instance.is_empty() && !self.binding_matches_instance(&binding.instance) {
                continue;
            }

            if !binding.memory.is_empty() && !self.info.memory_arrays.contains_key(&binding.memory)
            {
                bail!(
                    "memory binding refers to unknown memory '{}' in module '{}'",
                    binding.memory,
                    self.info.name
                );
            }
            if !binding.file.exists() {
                bail!("memory init file not found: {}", binding.file.display());
            }

            let names: Vec<String> = if binding.memory.is_empty() {
                self.info.memory_arrays.keys().cloned().collect()
            } else {
                vec![binding.memory.clone()]
            };

            for mem_name in names {
                if let Some(decl) = self.info.memory_arrays.get(&mem_name) {
                    let data = load_memory_txt_file(&binding.file, decl.word_width, decl.depth)?;
                    self.memory_state.insert(mem_name.clone(), data);
                    self.memory_access
                        .insert(mem_name, MemoryAccess::from_str(&binding.mem_type));
                }
            }
        }

        Ok(())
    }

    fn binding_matches_instance(&self, binding_instance: &str) -> bool {
        if self.instance_path.is_empty() {
            return false;
        }
        if self.instance_path == binding_instance {
            return true;
        }
        self.instance_path
            .ends_with(&format!(".{binding_instance}"))
    }

    fn collect_state_signals(&self) -> HashSet<String> {
        let mut signals = HashSet::new();
        for out in &self.info.outputs {
            signals.insert(out.clone());
        }

        fn collect(stmt: &Stmt, signals: &mut HashSet<String>) {
            match stmt {
                Stmt::Assign { target, .. } => match target {
                    AssignTarget::Signal { signal }
                    | AssignTarget::Bit { signal, .. }
                    | AssignTarget::Slice { signal, .. }
                    | AssignTarget::IndexedSignal { signal, .. } => {
                        signals.insert(signal.clone());
                    }
                    AssignTarget::Memory { .. } => {}
                },
                Stmt::Block(children) => {
                    for child in children {
                        collect(child, signals);
                    }
                }
                Stmt::If {
                    then_stmt,
                    else_stmt,
                    ..
                } => {
                    collect(then_stmt, signals);
                    if let Some(else_stmt) = else_stmt {
                        collect(else_stmt, signals);
                    }
                }
                Stmt::Case {
                    items,
                    default_stmt,
                    ..
                } => {
                    for item in items {
                        collect(&item.statement, signals);
                    }
                    if let Some(default_stmt) = default_stmt {
                        collect(default_stmt, signals);
                    }
                }
                Stmt::Empty | Stmt::Raw => {}
            }
        }

        for block in &self.info.sequential_blocks {
            collect(&block.statement, &mut signals);
        }

        signals
    }

    fn eval_expr_i128(&self, expr: &Expr, signal_values: &HashMap<String, u64>) -> i128 {
        let ctx = EvalContext {
            signals: signal_values,
            bus_info: &self.info.bus_info,
            memories: &self.memory_state,
        };
        expr.eval(&ctx)
    }

    fn eval_expr_u64(
        &self,
        expr: &Expr,
        signal_values: &HashMap<String, u64>,
        target_signal: Option<&str>,
    ) -> u64 {
        let mut v = self.eval_expr_i128(expr, signal_values) as u64;
        if let Some(sig) = target_signal {
            v = self.mask_to_signal(sig, v);
        }
        v
    }

    fn mask_to_signal(&self, signal: &str, value: u64) -> u64 {
        if let Some(bus) = self.info.bus_info.get(signal) {
            if bus.width > 1 {
                return value & bitmask_u64(bus.width);
            }
        }
        value & 1
    }

    fn resolve_signal_reference(
        &self,
        signal_ref: &str,
        signal_values: &HashMap<String, u64>,
    ) -> u64 {
        match Expr::parse(signal_ref.trim()) {
            Ok(expr) => self.eval_expr_i128(&expr, signal_values) as u64,
            Err(_) => signal_ref.trim().parse::<u64>().unwrap_or(0),
        }
    }

    fn evaluate_instantiation(
        &mut self,
        inst: &crate::model::Instantiation,
        signal_values: &mut HashMap<String, u64>,
        advance_seq_instances: bool,
    ) -> Result<()> {
        let module_info = self
            .shared
            .load_module_by_name(&inst.module_type, &self.module_dir)?;

        let mut inst_inputs = HashMap::new();
        for (port_name, signal_name) in &inst.connections {
            if !module_info.inputs.contains(port_name) {
                continue;
            }
            let mut value = self.resolve_signal_reference(signal_name, signal_values);
            if let Some(bus) = module_info.bus_info.get(port_name) {
                if bus.width > 1 {
                    value &= bitmask_u64(bus.width);
                } else {
                    value &= 1;
                }
            }
            inst_inputs.insert(port_name.clone(), value);
        }

        let instance_path = if self.instance_path.is_empty() {
            inst.instance_name.clone()
        } else {
            format!("{}.{}", self.instance_path, inst.instance_name)
        };

        if !self.instance_runtimes.contains_key(&inst.instance_name) {
            let runtime =
                RuntimeModule::new(module_info.clone(), self.shared.clone(), instance_path)?;
            self.instance_runtimes
                .insert(inst.instance_name.clone(), Box::new(runtime));
        }

        let runtime = self
            .instance_runtimes
            .get_mut(&inst.instance_name)
            .expect("runtime just inserted or existed");

        let outputs = if runtime.is_directly_sequential() {
            if advance_seq_instances {
                runtime.evaluate_cycle(&inst_inputs)?
            } else {
                runtime.peek_outputs(&inst_inputs)?
            }
        } else {
            runtime.evaluate(&inst_inputs, advance_seq_instances)?
        };

        for (port_name, signal_name) in &inst.connections {
            if !module_info.outputs.contains(port_name) {
                continue;
            }
            let out_val = outputs.get(port_name).copied().unwrap_or(0);
            self.assign_connection_target(signal_name, out_val, signal_values);
        }

        Ok(())
    }

    fn assign_connection_target(
        &self,
        target: &str,
        value: u64,
        signal_values: &mut HashMap<String, u64>,
    ) {
        let target_trim = target.trim();

        if let Some(caps) = RE_CONN_SLICE.captures(target_trim) {
            let bus_name = caps[1].to_string();
            let msb = caps[2].parse::<i32>().unwrap_or(0);
            let lsb = caps[3].parse::<i32>().unwrap_or(0);
            let width = (msb - lsb).unsigned_abs() + 1;
            let shift = msb.min(lsb) as u32;
            let mask = bitmask_u64(width);
            let current = signal_values.get(&bus_name).copied().unwrap_or(0);
            let updated = (current & !(mask << shift)) | ((value & mask) << shift);
            signal_values.insert(bus_name.clone(), updated);
            if let Some(bus) = self.info.bus_info.get(&bus_name) {
                if bus.width > 1 {
                    expand_bus_to_bits(&bus_name, updated, bus, signal_values);
                }
            }
            return;
        }

        if let Some(caps) = RE_CONN_BIT.captures(target_trim) {
            let bus_name = caps[1].to_string();
            let bit_idx = caps[2].parse::<u32>().unwrap_or(0);
            let current = signal_values.get(&bus_name).copied().unwrap_or(0);
            let updated = if value & 1 == 1 {
                current | (1_u64 << bit_idx)
            } else {
                current & !(1_u64 << bit_idx)
            };
            signal_values.insert(bus_name.clone(), updated);
            signal_values.insert(format!("{}[{}]", bus_name, bit_idx), value & 1);
            if let Some(bus) = self.info.bus_info.get(&bus_name) {
                if bus.width > 1 {
                    expand_bus_to_bits(&bus_name, updated, bus, signal_values);
                }
            }
            return;
        }

        signal_values.insert(target_trim.to_string(), value);
    }

    fn expand_known_buses(&self, signal_values: &mut HashMap<String, u64>) {
        let keys = signal_values.keys().cloned().collect::<Vec<_>>();
        for key in keys {
            if key.contains('[') {
                continue;
            }
            if let Some(bus) = self.info.bus_info.get(&key) {
                if bus.width > 1 {
                    let value = signal_values.get(&key).copied().unwrap_or(0);
                    expand_bus_to_bits(&key, value, bus, signal_values);
                }
            }
        }
    }

    fn clock_edge_active(
        &self,
        edge: ClockEdge,
        clock: &str,
        input_values: &HashMap<String, u64>,
    ) -> bool {
        match input_values.get(clock).copied() {
            Some(v) => match edge {
                ClockEdge::Posedge => v == 1,
                ClockEdge::Negedge => v == 0,
            },
            None => true,
        }
    }

    fn execute_statement(
        &mut self,
        statement: &Stmt,
        local_context: &mut HashMap<String, u64>,
        blocking_updates: &mut HashMap<String, u64>,
        nonblocking_updates: &mut HashMap<String, u64>,
        blocking_mem_updates: &mut HashMap<(String, usize), u64>,
        nonblocking_mem_updates: &mut HashMap<(String, usize), u64>,
    ) -> Result<()> {
        match statement {
            Stmt::Block(children) => {
                for child in children {
                    self.execute_statement(
                        child,
                        local_context,
                        blocking_updates,
                        nonblocking_updates,
                        blocking_mem_updates,
                        nonblocking_mem_updates,
                    )?;
                }
            }
            Stmt::If {
                condition,
                then_stmt,
                else_stmt,
            } => {
                let cond = self.eval_expr_i128(condition, local_context);
                if cond != 0 {
                    self.execute_statement(
                        then_stmt,
                        local_context,
                        blocking_updates,
                        nonblocking_updates,
                        blocking_mem_updates,
                        nonblocking_mem_updates,
                    )?;
                } else if let Some(else_stmt) = else_stmt {
                    self.execute_statement(
                        else_stmt,
                        local_context,
                        blocking_updates,
                        nonblocking_updates,
                        blocking_mem_updates,
                        nonblocking_mem_updates,
                    )?;
                }
            }
            Stmt::Case {
                expression,
                items,
                default_stmt,
            } => {
                let case_value = self.eval_expr_i128(expression, local_context);
                let mut matched = false;
                for item in items {
                    for label in &item.labels {
                        let label_value = self.eval_expr_i128(label, local_context);
                        if label_value == case_value {
                            self.execute_statement(
                                &item.statement,
                                local_context,
                                blocking_updates,
                                nonblocking_updates,
                                blocking_mem_updates,
                                nonblocking_mem_updates,
                            )?;
                            matched = true;
                            break;
                        }
                    }
                    if matched {
                        break;
                    }
                }

                if !matched {
                    if let Some(default_stmt) = default_stmt {
                        self.execute_statement(
                            default_stmt,
                            local_context,
                            blocking_updates,
                            nonblocking_updates,
                            blocking_mem_updates,
                            nonblocking_mem_updates,
                        )?;
                    }
                }
            }
            Stmt::Assign {
                blocking,
                target,
                expression,
            } => {
                let value = self.eval_expr_i128(expression, local_context) as u64;
                if *blocking {
                    self.record_assignment(
                        target,
                        value,
                        local_context,
                        blocking_updates,
                        blocking_mem_updates,
                    )?;
                    self.apply_to_context(target, value, local_context)?;
                } else {
                    self.record_assignment(
                        target,
                        value,
                        local_context,
                        nonblocking_updates,
                        nonblocking_mem_updates,
                    )?;
                }
            }
            Stmt::Empty | Stmt::Raw => {}
        }

        Ok(())
    }

    fn record_assignment(
        &self,
        target: &AssignTarget,
        value: u64,
        context: &HashMap<String, u64>,
        signal_updates: &mut HashMap<String, u64>,
        memory_updates: &mut HashMap<(String, usize), u64>,
    ) -> Result<()> {
        match target {
            AssignTarget::Memory { memory, index } => {
                let idx = self.eval_expr_i128(index, context).max(0) as usize;
                memory_updates.insert((memory.clone(), idx), value);
            }
            AssignTarget::Signal { signal } => {
                signal_updates.insert(signal.clone(), self.mask_to_signal(signal, value));
            }
            AssignTarget::Bit { signal, index } => {
                let current = signal_updates
                    .get(signal)
                    .copied()
                    .unwrap_or_else(|| *self.state.get(signal).unwrap_or(&0));
                let updated = if value & 1 == 1 {
                    current | (1_u64 << *index)
                } else {
                    current & !(1_u64 << *index)
                };
                signal_updates.insert(signal.clone(), updated);
            }
            AssignTarget::Slice { signal, msb, lsb } => {
                let current = signal_updates
                    .get(signal)
                    .copied()
                    .unwrap_or_else(|| *self.state.get(signal).unwrap_or(&0));
                let width = (msb - lsb).unsigned_abs() + 1;
                let shift = (*msb).min(*lsb) as u32;
                let mask = bitmask_u64(width);
                let updated = (current & !(mask << shift)) | ((value & mask) << shift);
                signal_updates.insert(signal.clone(), updated);
            }
            AssignTarget::IndexedSignal { signal, index } => {
                let bit_idx = self.eval_expr_i128(index, context).max(0) as u32;
                let current = signal_updates
                    .get(signal)
                    .copied()
                    .unwrap_or_else(|| *self.state.get(signal).unwrap_or(&0));
                let updated = if value & 1 == 1 {
                    current | (1_u64 << bit_idx)
                } else {
                    current & !(1_u64 << bit_idx)
                };
                signal_updates.insert(signal.clone(), updated);
            }
        }
        Ok(())
    }

    fn apply_to_context(
        &self,
        target: &AssignTarget,
        value: u64,
        context: &mut HashMap<String, u64>,
    ) -> Result<()> {
        match target {
            AssignTarget::Memory { .. } => {}
            AssignTarget::Signal { signal } => {
                let updated = self.mask_to_signal(signal, value);
                context.insert(signal.clone(), updated);
                if let Some(bus) = self.info.bus_info.get(signal) {
                    if bus.width > 1 {
                        expand_bus_to_bits(signal, updated, bus, context);
                    }
                }
            }
            AssignTarget::Bit { signal, index } => {
                let current = context.get(signal).copied().unwrap_or(0);
                let updated = if value & 1 == 1 {
                    current | (1_u64 << *index)
                } else {
                    current & !(1_u64 << *index)
                };
                context.insert(signal.clone(), updated);
                context.insert(format!("{}[{}]", signal, index), value & 1);
                if let Some(bus) = self.info.bus_info.get(signal) {
                    if bus.width > 1 {
                        expand_bus_to_bits(signal, updated, bus, context);
                    }
                }
            }
            AssignTarget::Slice { signal, msb, lsb } => {
                let current = context.get(signal).copied().unwrap_or(0);
                let width = (msb - lsb).unsigned_abs() + 1;
                let shift = (*msb).min(*lsb) as u32;
                let mask = bitmask_u64(width);
                let updated = (current & !(mask << shift)) | ((value & mask) << shift);
                context.insert(signal.clone(), updated);
                if let Some(bus) = self.info.bus_info.get(signal) {
                    if bus.width > 1 {
                        expand_bus_to_bits(signal, updated, bus, context);
                    }
                }
            }
            AssignTarget::IndexedSignal { signal, index } => {
                let bit_idx = self.eval_expr_i128(index, context).max(0) as u32;
                let current = context.get(signal).copied().unwrap_or(0);
                let updated = if value & 1 == 1 {
                    current | (1_u64 << bit_idx)
                } else {
                    current & !(1_u64 << bit_idx)
                };
                context.insert(signal.clone(), updated);
                context.insert(format!("{}[{}]", signal, bit_idx), value & 1);
                if let Some(bus) = self.info.bus_info.get(signal) {
                    if bus.width > 1 {
                        expand_bus_to_bits(signal, updated, bus, context);
                    }
                }
            }
        }
        Ok(())
    }

    fn commit_updates(
        &self,
        next_state: &mut HashMap<String, u64>,
        updates: &HashMap<String, u64>,
    ) {
        for (k, v) in updates {
            next_state.insert(k.clone(), *v);
        }
    }

    fn commit_memory_updates(&mut self, updates: &HashMap<(String, usize), u64>) {
        for ((memory, index), value) in updates {
            let Some(mem_data) = self.memory_state.get_mut(memory) else {
                continue;
            };
            if self
                .memory_access
                .get(memory)
                .copied()
                .unwrap_or(MemoryAccess::Ram)
                == MemoryAccess::Rom
            {
                continue;
            }
            if *index >= mem_data.len() {
                continue;
            }
            let width = self
                .info
                .memory_arrays
                .get(memory)
                .map(|d| d.word_width)
                .unwrap_or(1);
            mem_data[*index] = *value & bitmask_u64(width);
        }
    }
}

pub fn normalize_memory_bindings(
    test_data: &serde_json::Value,
    test_dir: &Path,
    default_module: &str,
) -> Vec<MemoryBinding> {
    let mut out = Vec::new();

    let mut add_binding = |entry: &serde_json::Value, mem_type: &str| {
        let Some(obj) = entry.as_object() else {
            return;
        };
        let file_value = obj
            .get("file")
            .or_else(|| obj.get("path"))
            .and_then(|v| v.as_str());
        let Some(file_value) = file_value else {
            return;
        };

        let mut path = PathBuf::from(file_value);
        if path.is_relative() {
            path = test_dir.join(path);
        }

        out.push(MemoryBinding {
            mem_type: obj
                .get("type")
                .and_then(|v| v.as_str())
                .unwrap_or(mem_type)
                .to_ascii_lowercase(),
            module: obj
                .get("module")
                .and_then(|v| v.as_str())
                .unwrap_or(default_module)
                .to_string(),
            instance: obj
                .get("instance")
                .or_else(|| obj.get("instance_path"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            memory: obj
                .get("memory")
                .or_else(|| obj.get("name"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            file: path,
        });
    };

    if let Some(arr) = test_data.get("memory_init").and_then(|v| v.as_array()) {
        for entry in arr {
            let mem_type = entry.get("type").and_then(|v| v.as_str()).unwrap_or("ram");
            add_binding(entry, mem_type);
        }
    }

    if let Some(obj) = test_data.get("memory_files").and_then(|v| v.as_object()) {
        for mt in ["rom", "ram"] {
            if let Some(value) = obj.get(mt) {
                if let Some(arr) = value.as_array() {
                    for entry in arr {
                        add_binding(entry, mt);
                    }
                } else if value.is_object() {
                    add_binding(value, mt);
                }
            }
        }
    }

    for mt in ["rom", "ram"] {
        if let Some(value) = test_data.get(mt) {
            if let Some(arr) = value.as_array() {
                for entry in arr {
                    add_binding(entry, mt);
                }
            } else if value.is_object() {
                add_binding(value, mt);
            }
        }
    }

    out
}

pub fn load_memory_txt_file(file_path: &Path, word_width: u32, depth: usize) -> Result<Vec<u64>> {
    let mut memory = vec![0_u64; depth];
    let max_word = if word_width >= 64 {
        u64::MAX
    } else {
        (1_u64 << word_width) - 1
    };

    let raw = fs::read_to_string(file_path)
        .with_context(|| format!("failed to read memory data {}", file_path.display()))?;

    let mut current_address = 0usize;
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with("//") {
            continue;
        }

        let (address, value_str) = if let Some((a, v)) = line.split_once(':') {
            let addr = parse_auto_u64(a.trim()).unwrap_or(0) as usize;
            (addr, v.trim())
        } else {
            (current_address, line)
        };

        if address >= depth {
            continue;
        }

        let value = parse_auto_u64(value_str).unwrap_or(0) & max_word;
        memory[address] = value;
        current_address = address + 1;
    }

    Ok(memory)
}

fn parse_auto_u64(raw: &str) -> Result<u64> {
    let clean = raw.replace('_', "");
    if clean.chars().all(|c| c == '0' || c == '1') {
        return Ok(u64::from_str_radix(&clean, 2)?);
    }
    if let Some(stripped) = clean.strip_prefix("0x") {
        return Ok(u64::from_str_radix(stripped, 16)?);
    }
    if let Some(stripped) = clean.strip_prefix("0b") {
        return Ok(u64::from_str_radix(stripped, 2)?);
    }
    if let Some(stripped) = clean.strip_prefix("0o") {
        return Ok(u64::from_str_radix(stripped, 8)?);
    }
    Ok(clean.parse::<u64>()?)
}

fn bitmask_u64(width: u32) -> u64 {
    if width >= 64 {
        u64::MAX
    } else {
        (1_u64 << width) - 1
    }
}

fn expand_bus_to_bits(
    bus_name: &str,
    bus_value: u64,
    bus_info: &BusInfo,
    signal_values: &mut HashMap<String, u64>,
) {
    let msb = bus_info.msb;
    let lsb = bus_info.lsb;
    let hi = msb.max(lsb);
    let lo = msb.min(lsb);

    for i in (lo..=hi).rev() {
        let bit_index = if msb >= lsb {
            (i - lsb).unsigned_abs()
        } else {
            (lsb - i).unsigned_abs()
        };
        let bit_value = (bus_value >> bit_index) & 1;
        signal_values.insert(format!("{}[{}]", bus_name, i), bit_value);
    }
}

fn collect_bus_from_bits(
    bus_name: &str,
    bus_info: &BusInfo,
    signal_values: &HashMap<String, u64>,
) -> u64 {
    let msb = bus_info.msb;
    let lsb = bus_info.lsb;
    let hi = msb.max(lsb);
    let lo = msb.min(lsb);
    let mut value = 0_u64;

    for i in (lo..=hi).rev() {
        let bit_index = if msb >= lsb {
            (i - lsb).unsigned_abs()
        } else {
            (lsb - i).unsigned_abs()
        };
        if let Some(bit) = signal_values.get(&format!("{}[{}]", bus_name, i)).copied() {
            value |= (bit & 1) << bit_index;
        }
    }

    value
}
