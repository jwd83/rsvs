use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use once_cell::sync::Lazy;
use regex::Regex;

use crate::expr::Expr;
use crate::model::{
    AssignTarget, BusInfo, CaseItem, ClockEdge, ConcatAssignment, Instantiation, MemoryDecl,
    ModuleInfo, SequentialBlock, SliceAssignment, Stmt,
};

static RE_LINE_COMMENT: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?m)//.*$").unwrap());
static RE_BLOCK_COMMENT: Lazy<Regex> = Lazy::new(|| Regex::new(r"/\*.*?\*/").unwrap());
static RE_MODULE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?is)\bmodule\s+(\w+)\s*\((.*?)\)\s*;").unwrap());
static RE_ASSIGN: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?is)\bassign\s+([^=]+?)\s*=\s*([^;]+?)\s*;").unwrap());
static RE_INST: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?is)\b(\w+)\s+(\w+)\s*\((.*?)\)\s*;").unwrap());
static RE_CONN: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?is)\.(\w+)\s*\(([^)]*)\)").unwrap());
static RE_WIRE_BUS_INIT: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?is)\bwire\s+\[(\d+)\s*:\s*(\d+)\]\s+(\w+)\s*=\s*([^;]+?)\s*;").unwrap()
});
static RE_WIRE_SINGLE_INIT: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?is)\bwire\s+(\w+)\s*=\s*([^;]+?)\s*;").unwrap());
static RE_WIRE_BUS: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?is)\bwire\s+\[(\d+)\s*:\s*(\d+)\]\s+([^;]+?)\s*;").unwrap());
static RE_WIRE_SINGLE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?is)\bwire\s+([^;]+?)\s*;").unwrap());
static RE_SIGNAL_BUS: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?is)\b(?:reg|logic)\b(?:\s+(?:signed|unsigned))?\s+\[(\d+)\s*:\s*(\d+)\]\s+([^;]+?)\s*;",
    )
    .unwrap()
});
static RE_SIGNAL_SINGLE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?is)\b(?:reg|logic)\b(?:\s+(?:signed|unsigned))?\s+([^;]+?)\s*;").unwrap()
});
static RE_MEMORY: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?is)\b(?:reg|logic)\b(?:\s+(?:signed|unsigned))?\s*(\[[^\]]+\])?\s+(\w+)\s*(\[[^\]]+\])\s*;").unwrap()
});
static RE_ALWAYS: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)always_ff\s*@\s*\(([^\)]+)\)").unwrap());
static RE_ASSIGN_STMT: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?is)^(.+?)(<=|=)(.+)$").unwrap());
static RE_SIGNAL_RANGE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"^\s*(\w+)\[(\d+)\s*:\s*(\d+)\]\s*$").unwrap());
static RE_SIGNAL_BIT: Lazy<Regex> = Lazy::new(|| Regex::new(r"^\s*(\w+)\[(\d+)\]\s*$").unwrap());

#[derive(Default)]
pub struct SystemVerilogParser;

impl SystemVerilogParser {
    pub fn parse_file(&self, path: &Path) -> Result<ModuleInfo> {
        let content = fs::read_to_string(path)
            .with_context(|| format!("failed to read SystemVerilog file: {}", path.display()))?;
        self.parse_content(&content, path)
    }

    fn parse_content(&self, raw: &str, file_path: &Path) -> Result<ModuleInfo> {
        let content = remove_comments(raw);

        let module_caps = RE_MODULE
            .captures(&content)
            .ok_or_else(|| anyhow!("no valid module declaration found"))?;
        let module_name = module_caps.get(1).unwrap().as_str().trim().to_string();
        let port_list = module_caps.get(2).unwrap().as_str().trim();

        let mut inputs = Vec::new();
        let mut outputs = Vec::new();
        let mut bus_info = HashMap::<String, BusInfo>::new();

        parse_port_list(port_list, &mut inputs, &mut outputs, &mut bus_info)?;

        let mut assignments = BTreeMap::<String, Expr>::new();
        let mut slice_assignments = Vec::<SliceAssignment>::new();
        let mut concat_assignments = Vec::<ConcatAssignment>::new();

        parse_wires(&content, &mut assignments, &mut bus_info)?;
        parse_signal_declarations(&content, &mut bus_info)?;

        let memory_arrays = parse_memory_arrays(&content);

        parse_assignments(
            &content,
            &mut assignments,
            &mut slice_assignments,
            &mut concat_assignments,
        )?;

        let instantiations = parse_instantiations(&content)?;
        let sequential_blocks = parse_sequential_blocks(&content, &memory_arrays)?;
        let mut clock_set = HashSet::new();
        for block in &sequential_blocks {
            clock_set.insert(block.clock.clone());
        }

        Ok(ModuleInfo {
            name: module_name,
            inputs,
            outputs,
            assignments,
            slice_assignments,
            concat_assignments,
            instantiations,
            sequential_blocks,
            clock_signals: clock_set.into_iter().collect(),
            bus_info,
            memory_arrays,
            file_path: file_path.to_path_buf(),
        })
    }
}

fn remove_comments(content: &str) -> String {
    let without_line = RE_LINE_COMMENT.replace_all(content, "");
    RE_BLOCK_COMMENT.replace_all(&without_line, "").to_string()
}

fn parse_sv_range(range_expr: &str) -> Result<(i32, i32, u32)> {
    let trimmed = range_expr.trim();
    let bracketed = trimmed.trim_start_matches('[').trim_end_matches(']').trim();
    let parts: Vec<&str> = bracketed.split(':').collect();
    if parts.len() != 2 {
        bail!("invalid range expression: {range_expr}");
    }
    let msb = parts[0].trim().parse::<i32>()?;
    let lsb = parts[1].trim().parse::<i32>()?;
    let width = (msb - lsb).unsigned_abs() + 1;
    Ok((msb, lsb, width))
}

fn parse_port_list(
    port_list: &str,
    inputs: &mut Vec<String>,
    outputs: &mut Vec<String>,
    bus_info: &mut HashMap<String, BusInfo>,
) -> Result<()> {
    let normalized = port_list
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace(" ,", ",")
        .replace(", ", ",");

    let tokens = tokenize_port_list(&normalized);

    let mut current_type: Option<String> = None;
    let mut current_section = String::new();

    for token in tokens {
        if token == "input" || token == "output" {
            if let Some(pt) = &current_type {
                parse_port_section(pt, &current_section, inputs, outputs, bus_info)?;
            }
            current_type = Some(token);
            current_section.clear();
            continue;
        }

        if matches!(
            token.as_str(),
            "wire" | "logic" | "reg" | "signed" | "unsigned"
        ) {
            continue;
        }

        if !current_section.is_empty() {
            current_section.push(' ');
        }
        current_section.push_str(&token);
    }

    if let Some(pt) = &current_type {
        parse_port_section(pt, &current_section, inputs, outputs, bus_info)?;
    }

    Ok(())
}

fn tokenize_port_list(port_list: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    let chars: Vec<char> = port_list.chars().collect();

    while i < chars.len() {
        if chars[i].is_whitespace() {
            i += 1;
            continue;
        }

        if chars[i] == '[' {
            let mut j = i + 1;
            let mut depth = 1;
            while j < chars.len() && depth > 0 {
                if chars[j] == '[' {
                    depth += 1;
                } else if chars[j] == ']' {
                    depth -= 1;
                }
                j += 1;
            }
            out.push(chars[i..j].iter().collect());
            i = j;
            continue;
        }

        if chars[i] == ',' {
            out.push(",".to_string());
            i += 1;
            continue;
        }

        if chars[i].is_ascii_alphanumeric() || chars[i] == '_' {
            let mut j = i + 1;
            while j < chars.len() && (chars[j].is_ascii_alphanumeric() || chars[j] == '_') {
                j += 1;
            }
            out.push(chars[i..j].iter().collect());
            i = j;
            continue;
        }

        i += 1;
    }

    out
}

fn parse_port_section(
    port_type: &str,
    section: &str,
    inputs: &mut Vec<String>,
    outputs: &mut Vec<String>,
    bus_info: &mut HashMap<String, BusInfo>,
) -> Result<()> {
    let trimmed = section.trim();
    if trimmed.is_empty() {
        return Ok(());
    }

    if trimmed.starts_with('[') {
        let close = trimmed
            .find(']')
            .ok_or_else(|| anyhow!("malformed bus port section: {trimmed}"))?;
        let range = &trimmed[..=close];
        let names_str = trimmed[close + 1..].trim();
        let (msb, lsb, width) = parse_sv_range(range)?;

        for raw_name in names_str.split(',') {
            let name = raw_name.trim();
            if name.is_empty() {
                continue;
            }
            bus_info.insert(name.to_string(), BusInfo { msb, lsb, width });
            if port_type == "input" {
                inputs.push(name.to_string());
            } else {
                outputs.push(name.to_string());
            }
        }
    } else {
        for raw_name in trimmed.split(',') {
            let name = raw_name.trim();
            if name.is_empty() {
                continue;
            }
            bus_info
                .entry(name.to_string())
                .or_insert_with(BusInfo::single_bit);
            if port_type == "input" {
                inputs.push(name.to_string());
            } else {
                outputs.push(name.to_string());
            }
        }
    }

    Ok(())
}

fn parse_wires(
    content: &str,
    assignments: &mut BTreeMap<String, Expr>,
    bus_info: &mut HashMap<String, BusInfo>,
) -> Result<()> {
    for caps in RE_WIRE_BUS_INIT.captures_iter(content) {
        let msb = caps[1].parse::<i32>()?;
        let lsb = caps[2].parse::<i32>()?;
        let wire_name = caps[3].trim();
        let expr = caps[4].trim();
        let width = (msb - lsb).unsigned_abs() + 1;

        bus_info.insert(wire_name.to_string(), BusInfo { msb, lsb, width });
        assignments.insert(wire_name.to_string(), Expr::parse(expr)?);
    }

    for caps in RE_WIRE_SINGLE_INIT.captures_iter(content) {
        let wire_name = caps[1].trim();
        let expr = caps[2].trim();
        if !bus_info.contains_key(wire_name) {
            bus_info.insert(wire_name.to_string(), BusInfo::single_bit());
            assignments.insert(wire_name.to_string(), Expr::parse(expr)?);
        }
    }

    for caps in RE_WIRE_BUS.captures_iter(content) {
        let msb = caps[1].parse::<i32>()?;
        let lsb = caps[2].parse::<i32>()?;
        let names_str = caps[3].trim();
        let width = (msb - lsb).unsigned_abs() + 1;

        for raw_name in names_str.split(',') {
            let name = raw_name.trim();
            if name.is_empty() || !is_valid_signal_name(name) {
                continue;
            }
            bus_info
                .entry(name.to_string())
                .or_insert(BusInfo { msb, lsb, width });
        }
    }

    for caps in RE_WIRE_SINGLE.captures_iter(content) {
        let names_str = caps[1].trim();
        if names_str.starts_with('[') {
            continue;
        }
        for raw_name in names_str.split(',') {
            let name = raw_name.trim();
            if name.is_empty() || !is_valid_signal_name(name) {
                continue;
            }
            bus_info
                .entry(name.to_string())
                .or_insert_with(BusInfo::single_bit);
        }
    }

    Ok(())
}

fn parse_signal_declarations(content: &str, bus_info: &mut HashMap<String, BusInfo>) -> Result<()> {
    for caps in RE_SIGNAL_BUS.captures_iter(content) {
        let msb = caps[1].parse::<i32>()?;
        let lsb = caps[2].parse::<i32>()?;
        let names = caps[3].trim();
        let width = (msb - lsb).unsigned_abs() + 1;

        for raw_name in names.split(',') {
            let name = raw_name.trim();
            if !is_valid_signal_name(name) {
                continue;
            }
            bus_info
                .entry(name.to_string())
                .or_insert(BusInfo { msb, lsb, width });
        }
    }

    for caps in RE_SIGNAL_SINGLE.captures_iter(content) {
        let names = caps[1].trim();
        if names.starts_with('[') {
            continue;
        }
        for raw_name in names.split(',') {
            let name = raw_name.trim();
            if !is_valid_signal_name(name) {
                continue;
            }
            bus_info
                .entry(name.to_string())
                .or_insert_with(BusInfo::single_bit);
        }
    }

    Ok(())
}

fn parse_memory_arrays(content: &str) -> HashMap<String, MemoryDecl> {
    let mut memory_arrays = HashMap::new();

    for caps in RE_MEMORY.captures_iter(content) {
        let packed = caps.get(1).map(|m| m.as_str().trim().to_string());
        let memory_name = caps[2].trim().to_string();
        let unpacked = caps[3].trim();

        let (word_msb, word_lsb, word_width) = match packed {
            Some(p) => parse_sv_range(&p).unwrap_or((0, 0, 1)),
            None => (0, 0, 1),
        };

        let (index_msb, index_lsb, depth_w) = match parse_sv_range(unpacked) {
            Ok(v) => v,
            Err(_) => continue,
        };

        memory_arrays.insert(
            memory_name,
            MemoryDecl {
                word_msb,
                word_lsb,
                word_width,
                index_msb,
                index_lsb,
                depth: depth_w as usize,
            },
        );
    }

    memory_arrays
}

fn parse_assignments(
    content: &str,
    assignments: &mut BTreeMap<String, Expr>,
    slice_assignments: &mut Vec<SliceAssignment>,
    concat_assignments: &mut Vec<ConcatAssignment>,
) -> Result<()> {
    for caps in RE_ASSIGN.captures_iter(content) {
        let target_raw = caps[1].trim();
        let expr_raw = caps[2].trim();
        let expr = Expr::parse(expr_raw)?;

        if target_raw.starts_with('{') && target_raw.ends_with('}') {
            let inner = &target_raw[1..target_raw.len() - 1];
            let targets = split_csv_top_level(inner)
                .into_iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>();
            concat_assignments.push(ConcatAssignment {
                targets,
                expression: expr,
            });
            continue;
        }

        if let Some(caps2) = RE_SIGNAL_RANGE.captures(target_raw) {
            let signal = caps2[1].to_string();
            let msb = caps2[2].parse::<i32>()?;
            let lsb = caps2[3].parse::<i32>()?;
            slice_assignments.push(SliceAssignment {
                signal,
                msb,
                lsb,
                expression: expr,
            });
            continue;
        }

        let signal = target_raw
            .split('[')
            .next()
            .unwrap_or(target_raw)
            .trim()
            .to_string();
        assignments.insert(signal, expr);
    }

    Ok(())
}

fn parse_instantiations(content: &str) -> Result<Vec<Instantiation>> {
    let reserved = HashSet::from([
        "module",
        "if",
        "case",
        "for",
        "while",
        "assign",
        "always_ff",
        "always",
        "begin",
        "end",
        "else",
        "wire",
        "logic",
        "reg",
        "input",
        "output",
        "default",
    ]);

    let mut instantiations = Vec::new();
    for caps in RE_INST.captures_iter(content) {
        let module_type = caps[1].trim().to_string();
        let instance_name = caps[2].trim().to_string();
        if reserved.contains(module_type.as_str()) {
            continue;
        }
        if instance_name == "(" {
            continue;
        }
        let conn_block = caps[3].trim();

        let mut connections = BTreeMap::new();
        for conn_caps in RE_CONN.captures_iter(conn_block) {
            let port = conn_caps[1].trim().to_string();
            let signal = conn_caps[2].trim().to_string();
            connections.insert(port, signal);
        }

        if connections.is_empty() {
            continue;
        }

        instantiations.push(Instantiation {
            module_type,
            instance_name,
            connections,
        });
    }

    Ok(instantiations)
}

fn parse_sequential_blocks(
    content: &str,
    memory_arrays: &HashMap<String, MemoryDecl>,
) -> Result<Vec<SequentialBlock>> {
    let mut blocks = Vec::new();
    let mut pos = 0usize;
    let mut order = 0usize;

    while let Some(caps) = RE_ALWAYS.captures(&content[pos..]) {
        let m = caps.get(0).unwrap();
        let sens = caps.get(1).unwrap().as_str().trim().to_string();
        let abs_start = pos + m.start();
        let mut body_start = pos + m.end();

        let (clock, edge) = parse_sensitivity_list(&sens);

        body_start = skip_ws(content, body_start);
        if body_start >= content.len() {
            break;
        }

        let (statement, next_pos) = if keyword_at(content, body_start, "begin") {
            let end_pos = find_matching_begin_end(content, body_start)?;
            let inner = &content[body_start + "begin".len()..end_pos];
            let parsed = parse_statement_block(inner, memory_arrays)?;
            (parsed, end_pos + "end".len())
        } else {
            parse_statement(content, body_start, memory_arrays)?
        };

        blocks.push(SequentialBlock {
            clock,
            edge,
            statement,
            order,
        });
        order += 1;

        pos = next_pos.max(abs_start + 1);
    }

    Ok(blocks)
}

fn parse_sensitivity_list(s: &str) -> (String, ClockEdge) {
    let entries = s
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|x| !x.is_empty())
        .collect::<Vec<_>>();

    if entries.is_empty() {
        return ("clk".to_string(), ClockEdge::Posedge);
    }

    if entries.len() >= 2
        && (entries[0].eq_ignore_ascii_case("posedge")
            || entries[0].eq_ignore_ascii_case("negedge"))
    {
        let edge = if entries[0].eq_ignore_ascii_case("negedge") {
            ClockEdge::Negedge
        } else {
            ClockEdge::Posedge
        };
        return (entries[1].to_string(), edge);
    }

    (entries[0].to_string(), ClockEdge::Posedge)
}

fn parse_statement_block(
    content: &str,
    memory_arrays: &HashMap<String, MemoryDecl>,
) -> Result<Stmt> {
    let mut stmts = Vec::new();
    let mut pos = 0usize;
    while pos < content.len() {
        pos = skip_ws(content, pos);
        if pos >= content.len() {
            break;
        }
        let (stmt, next) = parse_statement(content, pos, memory_arrays)?;
        if !matches!(stmt, Stmt::Empty) {
            stmts.push(stmt);
        }
        pos = next;
    }
    Ok(Stmt::Block(stmts))
}

fn parse_statement(
    text: &str,
    mut pos: usize,
    memory_arrays: &HashMap<String, MemoryDecl>,
) -> Result<(Stmt, usize)> {
    pos = skip_ws(text, pos);
    if pos >= text.len() {
        return Ok((Stmt::Empty, pos));
    }

    if keyword_at(text, pos, "begin") {
        let end_pos = find_matching_begin_end(text, pos)?;
        let inner = &text[pos + "begin".len()..end_pos];
        let stmt = parse_statement_block(inner, memory_arrays)?;
        return Ok((stmt, end_pos + "end".len()));
    }

    if keyword_at(text, pos, "if") {
        return parse_if_statement(text, pos, memory_arrays);
    }

    if keyword_at(text, pos, "case") {
        return parse_case_statement(text, pos, memory_arrays);
    }

    if text[pos..].starts_with(';') {
        return Ok((Stmt::Empty, pos + 1));
    }

    let (statement_text, next) = consume_until_delimiter(text, pos, ';', false)?;
    let parsed = parse_assignment_statement(&statement_text, memory_arrays)?;
    Ok((parsed, next))
}

fn parse_if_statement(
    text: &str,
    pos: usize,
    memory_arrays: &HashMap<String, MemoryDecl>,
) -> Result<(Stmt, usize)> {
    let cond_open = text[pos..]
        .find('(')
        .map(|x| pos + x)
        .ok_or_else(|| anyhow!("malformed if statement"))?;
    let (condition_raw, after_cond) = extract_parenthesized(text, cond_open)?;
    let condition = Expr::parse(condition_raw.trim())?;

    let (then_stmt, mut cursor) = parse_statement(text, after_cond, memory_arrays)?;
    cursor = skip_ws(text, cursor);

    let mut else_stmt = None;
    if keyword_at(text, cursor, "else") {
        let (parsed_else, next) = parse_statement(text, cursor + "else".len(), memory_arrays)?;
        else_stmt = Some(Box::new(parsed_else));
        cursor = next;
    }

    Ok((
        Stmt::If {
            condition,
            then_stmt: Box::new(then_stmt),
            else_stmt,
        },
        cursor,
    ))
}

fn parse_case_statement(
    text: &str,
    pos: usize,
    memory_arrays: &HashMap<String, MemoryDecl>,
) -> Result<(Stmt, usize)> {
    let expr_open = text[pos..]
        .find('(')
        .map(|x| pos + x)
        .ok_or_else(|| anyhow!("malformed case statement"))?;
    let (expr_raw, mut cursor) = extract_parenthesized(text, expr_open)?;
    let expression = Expr::parse(expr_raw.trim())?;

    let mut items = Vec::new();
    let mut default_stmt = None;

    while cursor < text.len() {
        cursor = skip_ws(text, cursor);
        if keyword_at(text, cursor, "endcase") {
            cursor += "endcase".len();
            break;
        }

        let (label_text, after_colon) = consume_until_delimiter(text, cursor, ':', true)?;
        let labels = split_csv_top_level(&label_text)
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>();

        let (stmt, next_cursor) = parse_statement(text, after_colon, memory_arrays)?;

        if labels.iter().any(|l| l == "default") {
            default_stmt = Some(Box::new(stmt));
        } else {
            let mut parsed_labels = Vec::new();
            for label in labels {
                parsed_labels.push(Expr::parse(&label)?);
            }
            items.push(CaseItem {
                labels: parsed_labels,
                statement: stmt,
            });
        }

        cursor = next_cursor;
    }

    Ok((
        Stmt::Case {
            expression,
            items,
            default_stmt,
        },
        cursor,
    ))
}

fn parse_assignment_statement(
    statement_text: &str,
    memory_arrays: &HashMap<String, MemoryDecl>,
) -> Result<Stmt> {
    let trimmed = statement_text.trim();
    if trimmed.is_empty() {
        return Ok(Stmt::Empty);
    }

    let caps = match RE_ASSIGN_STMT.captures(trimmed) {
        Some(c) => c,
        None => return Ok(Stmt::Raw),
    };

    let lhs = caps[1].trim();
    let op = caps[2].trim();
    let rhs = caps[3].trim();

    let target = parse_assignment_target(lhs, memory_arrays)?;
    let expression = Expr::parse(rhs)?;

    Ok(Stmt::Assign {
        blocking: op == "=",
        target,
        expression,
    })
}

fn parse_assignment_target(
    raw: &str,
    memory_arrays: &HashMap<String, MemoryDecl>,
) -> Result<AssignTarget> {
    let text = raw.trim();

    if let Some(caps) = RE_SIGNAL_RANGE.captures(text) {
        return Ok(AssignTarget::Slice {
            signal: caps[1].to_string(),
            msb: caps[2].parse::<i32>()?,
            lsb: caps[3].parse::<i32>()?,
        });
    }

    if let Some(caps) = RE_SIGNAL_BIT.captures(text) {
        let signal = caps[1].to_string();
        let idx = caps[2].parse::<u32>()?;
        if memory_arrays.contains_key(&signal) {
            return Ok(AssignTarget::Memory {
                memory: signal,
                index: Expr::Number(idx as i128),
            });
        }
        return Ok(AssignTarget::Bit { signal, index: idx });
    }

    if let Some((base, inner)) = split_single_index(text) {
        if memory_arrays.contains_key(&base) {
            return Ok(AssignTarget::Memory {
                memory: base,
                index: Expr::parse(inner.trim())?,
            });
        }
        return Ok(AssignTarget::IndexedSignal {
            signal: base,
            index: Expr::parse(inner.trim())?,
        });
    }

    Ok(AssignTarget::Signal {
        signal: text.to_string(),
    })
}

fn split_single_index(raw: &str) -> Option<(String, &str)> {
    let trimmed = raw.trim();
    let lb = trimmed.find('[')?;
    if !trimmed.ends_with(']') {
        return None;
    }
    let base = trimmed[..lb].trim();
    if base.is_empty() {
        return None;
    }
    let inner = &trimmed[lb + 1..trimmed.len() - 1];
    Some((base.to_string(), inner))
}

fn find_matching_begin_end(text: &str, begin_pos: usize) -> Result<usize> {
    let mut depth = 1i32;
    let mut pos = begin_pos + "begin".len();

    while pos < text.len() {
        if keyword_at(text, pos, "begin") {
            depth += 1;
            pos += "begin".len();
            continue;
        }
        if keyword_at(text, pos, "end") {
            depth -= 1;
            if depth == 0 {
                return Ok(pos);
            }
            pos += "end".len();
            continue;
        }
        pos += 1;
    }

    bail!("unmatched begin/end block")
}

fn extract_parenthesized(text: &str, open_pos: usize) -> Result<(&str, usize)> {
    let bytes = text.as_bytes();
    let mut depth = 0i32;
    let mut pos = open_pos;
    let start = open_pos + 1;

    while pos < bytes.len() {
        match bytes[pos] as char {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Ok((&text[start..pos], pos + 1));
                }
            }
            _ => {}
        }
        pos += 1;
    }

    bail!("unmatched parentheses")
}

fn consume_until_delimiter(
    text: &str,
    mut pos: usize,
    delimiter: char,
    error_on_missing: bool,
) -> Result<(String, usize)> {
    let bytes = text.as_bytes();
    let start = pos;
    let mut p = 0i32;
    let mut b = 0i32;
    let mut c = 0i32;

    while pos < bytes.len() {
        let ch = bytes[pos] as char;
        match ch {
            '(' => p += 1,
            ')' => p -= 1,
            '[' => b += 1,
            ']' => b -= 1,
            '{' => c += 1,
            '}' => c -= 1,
            _ => {}
        }

        if ch == delimiter && p == 0 && b == 0 && c == 0 {
            return Ok((text[start..pos].to_string(), pos + 1));
        }
        pos += 1;
    }

    if error_on_missing {
        bail!("missing delimiter {delimiter}");
    }

    Ok((text[start..].to_string(), text.len()))
}

fn skip_ws(text: &str, mut pos: usize) -> usize {
    let bytes = text.as_bytes();
    while pos < bytes.len() && (bytes[pos] as char).is_whitespace() {
        pos += 1;
    }
    pos
}

fn keyword_at(text: &str, pos: usize, keyword: &str) -> bool {
    if pos + keyword.len() > text.len() {
        return false;
    }
    if !text[pos..].starts_with(keyword) {
        return false;
    }

    let before_ok = if pos == 0 {
        true
    } else {
        let ch = text.as_bytes()[pos - 1] as char;
        !(ch.is_ascii_alphanumeric() || ch == '_')
    };
    let end = pos + keyword.len();
    let after_ok = if end >= text.len() {
        true
    } else {
        let ch = text.as_bytes()[end] as char;
        !(ch.is_ascii_alphanumeric() || ch == '_')
    };
    before_ok && after_ok
}

fn is_valid_signal_name(name: &str) -> bool {
    if name.is_empty() || name.contains('[') {
        return false;
    }
    if !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return false;
    }
    let reserved = [
        "input", "output", "wire", "logic", "reg", "signed", "unsigned",
    ];
    !reserved.contains(&name)
}

fn split_csv_top_level(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut p = 0i32;
    let mut b = 0i32;
    let mut c = 0i32;
    let chars: Vec<char> = text.chars().collect();

    for (idx, ch) in chars.iter().enumerate() {
        match ch {
            '(' => p += 1,
            ')' => p -= 1,
            '[' => b += 1,
            ']' => b -= 1,
            '{' => c += 1,
            '}' => c -= 1,
            ',' if p == 0 && b == 0 && c == 0 => {
                out.push(chars[start..idx].iter().collect::<String>());
                start = idx + 1;
            }
            _ => {}
        }
    }

    if start <= chars.len() {
        out.push(chars[start..].iter().collect::<String>());
    }

    out
}

pub fn find_module_file(module_name: &str, near_path: &Path) -> Option<PathBuf> {
    let candidates = [
        near_path.join(format!("{module_name}.sv")),
        PathBuf::from(format!("{module_name}.sv")),
    ];

    candidates.into_iter().find(|p| p.exists())
}
