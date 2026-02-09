mod expr;
mod model;
mod parser;
mod sim;

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use anyhow::{Context, Result, anyhow};
use clap::Parser;
use serde_json::Value;

use crate::sim::{RuntimeModule, SharedContext, normalize_memory_bindings};

#[derive(Parser, Debug)]
#[command(name = "pysvsim-rs")]
#[command(about = "Rust SystemVerilog simulator for the PySVSim subset")]
struct Args {
    #[arg(long)]
    file: PathBuf,

    #[arg(long)]
    test: Option<PathBuf>,

    #[arg(long, default_value_t = 256)]
    max_combinations: usize,
}

fn main() {
    if let Err(err) = run() {
        eprintln!("error: {err:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let args = Args::parse();
    let sv_file = args.file;

    if !sv_file.exists() {
        return Err(anyhow!(
            "SystemVerilog file not found: {}",
            sv_file.display()
        ));
    }

    let test_file = resolve_test_file(&sv_file, args.test.as_deref());

    let test_data = if let Some(tf) = &test_file {
        Some(read_json(tf)?)
    } else {
        None
    };

    let shared = Rc::new(SharedContext::new());

    if let Some(td) = &test_data {
        let test_dir = test_file
            .as_ref()
            .and_then(|p| p.parent())
            .unwrap_or_else(|| Path::new("."));
        let tmp_info = shared.load_module_from_path(&sv_file)?;
        let bindings = normalize_memory_bindings(td, test_dir, &tmp_info.name);
        shared.set_memory_bindings(bindings);
    }

    let top_info = shared.load_module_from_path(&sv_file)?;
    let mut runtime = RuntimeModule::new(top_info.clone(), shared.clone(), String::new())?;

    let nand_count = runtime.count_nand_gates().unwrap_or(0);
    println!("Module: {}", top_info.name);
    println!("NAND gate count: {nand_count}");

    let is_sequential = shared
        .module_has_sequential(
            &top_info.name,
            sv_file.parent().unwrap_or_else(|| Path::new(".")),
        )
        .unwrap_or_else(|_| runtime.is_directly_sequential());

    if let Some(tests) = test_data {
        let (passed, total) = run_tests(&mut runtime, &tests, is_sequential)?;
        println!("\nTest Results: {passed}/{total} passed");
        if passed != total {
            return Err(anyhow!("some tests failed"));
        }
    } else if !is_sequential {
        let rows = generate_truth_table(&mut runtime, args.max_combinations)?;
        print_truth_table(&runtime, &rows);
    } else {
        println!("Sequential module: truth table generation skipped");
    }

    Ok(())
}

fn resolve_test_file(sv_file: &Path, explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = explicit {
        return Some(p.to_path_buf());
    }

    let base = sv_file.with_extension("json");
    if base.exists() {
        return Some(base);
    }

    let stem = sv_file
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("module");
    for candidate in [
        sv_file
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(format!("{stem}_test.json")),
        sv_file
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(format!("{stem}_tests.json")),
    ] {
        if candidate.exists() {
            return Some(candidate);
        }
    }

    None
}

fn read_json(path: &Path) -> Result<Value> {
    let raw = fs::read_to_string(path)
        .with_context(|| format!("failed reading test json {}", path.display()))?;
    let parsed = serde_json::from_str::<Value>(&raw)
        .with_context(|| format!("failed parsing test json {}", path.display()))?;
    Ok(parsed)
}

fn run_tests(
    runtime: &mut RuntimeModule,
    tests: &Value,
    module_is_sequential: bool,
) -> Result<(usize, usize)> {
    let mut passed = 0usize;
    let mut total = 0usize;

    if let Some(arr) = tests.as_array() {
        for (i, test) in arr.iter().enumerate() {
            let obj = test
                .as_object()
                .ok_or_else(|| anyhow!("test case at index {i} is not an object"))?;
            let expected = obj
                .get("expect")
                .or_else(|| obj.get("expected"))
                .and_then(|v| v.as_object())
                .cloned()
                .unwrap_or_default();

            let mut inputs = HashMap::new();
            for (k, v) in obj {
                if k == "expect" || k == "expected" || k == "name" || k == "description" {
                    continue;
                }
                inputs.insert(k.to_string(), json_to_u64(v)?);
            }

            let outputs = runtime.evaluate(&inputs, true)?;
            let ok = outputs_match(&outputs, &expected)?;
            total += 1;
            if ok {
                passed += 1;
            } else {
                println!(
                    "FAILED test #{i}: inputs={inputs:?}, expected={expected:?}, got={outputs:?}"
                );
            }
        }
        return Ok((passed, total));
    }

    let obj = tests
        .as_object()
        .ok_or_else(|| anyhow!("test data must be object or array"))?;

    let old_sequential = obj
        .get("test_type")
        .and_then(|v| v.as_str())
        .map(|s| s.eq_ignore_ascii_case("sequential"))
        .unwrap_or(false);
    let new_sequential = obj
        .get("sequential")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
        || obj.get("test_cases").is_some();

    if old_sequential || new_sequential || module_is_sequential {
        runtime.reset_state()?;
    }

    if old_sequential {
        let cycles = obj
            .get("test_cycles")
            .and_then(|v| v.as_array())
            .ok_or_else(|| anyhow!("test_type=sequential requires test_cycles array"))?;
        for (i, cycle) in cycles.iter().enumerate() {
            let cobj = cycle
                .as_object()
                .ok_or_else(|| anyhow!("cycle entry {i} must be object"))?;
            let inputs_obj = cobj
                .get("inputs")
                .and_then(|v| v.as_object())
                .cloned()
                .unwrap_or_default();
            let expected_obj = cobj
                .get("expected_outputs")
                .and_then(|v| v.as_object())
                .cloned()
                .unwrap_or_default();

            let inputs = json_obj_to_u64_map(&inputs_obj)?;
            let outputs = runtime.evaluate_cycle(&inputs)?;
            let ok = outputs_match(&outputs, &expected_obj)?;
            total += 1;
            if ok {
                passed += 1;
            } else {
                println!(
                    "FAILED cycle #{i}: inputs={inputs:?}, expected={expected_obj:?}, got={outputs:?}"
                );
            }
        }
        return Ok((passed, total));
    }

    if new_sequential {
        let test_cases = obj
            .get("test_cases")
            .and_then(|v| v.as_array())
            .ok_or_else(|| anyhow!("sequential format requires test_cases array"))?;

        for (case_idx, case) in test_cases.iter().enumerate() {
            let cobj = case
                .as_object()
                .ok_or_else(|| anyhow!("test_case {case_idx} must be object"))?;
            if let Some(sequence) = cobj.get("sequence").and_then(|v| v.as_array()) {
                let mut case_ok = true;
                for (step_idx, step) in sequence.iter().enumerate() {
                    let sobj = step
                        .as_object()
                        .ok_or_else(|| anyhow!("sequence step {step_idx} must be object"))?;
                    let inputs_obj = sobj
                        .get("inputs")
                        .and_then(|v| v.as_object())
                        .cloned()
                        .unwrap_or_default();
                    let expected_obj = sobj
                        .get("expected")
                        .and_then(|v| v.as_object())
                        .cloned()
                        .unwrap_or_default();

                    let inputs = json_obj_to_u64_map(&inputs_obj)?;
                    let outputs = runtime.evaluate_cycle(&inputs)?;
                    if !outputs_match(&outputs, &expected_obj)? {
                        case_ok = false;
                        println!(
                            "FAILED test_case #{case_idx} step #{step_idx}: inputs={inputs:?}, expected={expected_obj:?}, got={outputs:?}"
                        );
                        break;
                    }
                }
                total += 1;
                if case_ok {
                    passed += 1;
                }
            } else {
                let inputs_obj = cobj
                    .get("inputs")
                    .and_then(|v| v.as_object())
                    .cloned()
                    .unwrap_or_default();
                let expected_obj = cobj
                    .get("expected")
                    .and_then(|v| v.as_object())
                    .cloned()
                    .unwrap_or_default();

                let inputs = json_obj_to_u64_map(&inputs_obj)?;
                let outputs = if module_is_sequential {
                    runtime.evaluate_cycle(&inputs)?
                } else {
                    runtime.evaluate(&inputs, true)?
                };

                let ok = outputs_match(&outputs, &expected_obj)?;
                total += 1;
                if ok {
                    passed += 1;
                } else {
                    println!(
                        "FAILED test_case #{case_idx}: inputs={inputs:?}, expected={expected_obj:?}, got={outputs:?}"
                    );
                }
            }
        }
        return Ok((passed, total));
    }

    let test_cases = obj
        .get("test_cases")
        .and_then(|v| v.as_array())
        .ok_or_else(|| anyhow!("expected list tests or test_cases object format"))?;
    for (i, test) in test_cases.iter().enumerate() {
        let tobj = test
            .as_object()
            .ok_or_else(|| anyhow!("test_case {i} must be object"))?;
        let inputs_obj = tobj
            .get("inputs")
            .and_then(|v| v.as_object())
            .cloned()
            .unwrap_or_default();
        let expected_obj = tobj
            .get("expected")
            .and_then(|v| v.as_object())
            .cloned()
            .unwrap_or_default();

        let inputs = json_obj_to_u64_map(&inputs_obj)?;
        let outputs = runtime.evaluate(&inputs, true)?;
        let ok = outputs_match(&outputs, &expected_obj)?;
        total += 1;
        if ok {
            passed += 1;
        } else {
            println!(
                "FAILED test_case #{i}: inputs={inputs:?}, expected={expected_obj:?}, got={outputs:?}"
            );
        }
    }

    Ok((passed, total))
}

fn outputs_match(
    actual: &HashMap<String, u64>,
    expected: &serde_json::Map<String, Value>,
) -> Result<bool> {
    for (name, expected_value_json) in expected {
        let expected_value = json_to_u64(expected_value_json)?;
        if actual.get(name).copied().unwrap_or(0) != expected_value {
            return Ok(false);
        }
    }
    Ok(true)
}

fn json_obj_to_u64_map(obj: &serde_json::Map<String, Value>) -> Result<HashMap<String, u64>> {
    let mut out = HashMap::new();
    for (k, v) in obj {
        out.insert(k.to_string(), json_to_u64(v)?);
    }
    Ok(out)
}

fn json_to_u64(v: &Value) -> Result<u64> {
    match v {
        Value::Number(n) => n
            .as_u64()
            .or_else(|| n.as_i64().map(|x| x as u64))
            .ok_or_else(|| anyhow!("number is not representable as u64")),
        Value::Bool(b) => Ok(u64::from(*b)),
        Value::String(s) => parse_u64_string(s),
        _ => Err(anyhow!("unsupported json value for signal: {v}")),
    }
}

fn parse_u64_string(s: &str) -> Result<u64> {
    let clean = s.trim().replace('_', "");
    if let Some((width, base, digits)) = parse_sv_literal_string(&clean) {
        let parsed = match base {
            'b' => u64::from_str_radix(digits, 2)?,
            'h' => u64::from_str_radix(digits, 16)?,
            'd' => digits.parse::<u64>()?,
            _ => return Err(anyhow!("unsupported literal base")),
        };
        let mask = if width >= 64 {
            u64::MAX
        } else {
            (1_u64 << width) - 1
        };
        return Ok(parsed & mask);
    }

    if let Some(hex) = clean.strip_prefix("0x") {
        return Ok(u64::from_str_radix(hex, 16)?);
    }
    if let Some(bin) = clean.strip_prefix("0b") {
        return Ok(u64::from_str_radix(bin, 2)?);
    }
    if let Some(oct) = clean.strip_prefix("0o") {
        return Ok(u64::from_str_radix(oct, 8)?);
    }

    if clean.chars().all(|c| c == '0' || c == '1') {
        return Ok(u64::from_str_radix(&clean, 2)?);
    }

    Ok(clean.parse::<u64>()?)
}

fn parse_sv_literal_string(s: &str) -> Option<(u32, char, &str)> {
    let (w, rhs) = s.split_once('\'')?;
    let width = w.parse::<u32>().ok()?;
    let mut chars = rhs.chars();
    let base = chars.next()?.to_ascii_lowercase();
    if !matches!(base, 'b' | 'h' | 'd') {
        return None;
    }
    let digits = chars.as_str();
    Some((width, base, digits))
}

fn generate_truth_table(
    runtime: &mut RuntimeModule,
    max_combinations: usize,
) -> Result<Vec<HashMap<String, u64>>> {
    let (inputs, bus_info) = {
        let info = runtime.info();
        (info.inputs.clone(), info.bus_info.clone())
    };

    let total_bits = inputs
        .iter()
        .map(|name| bus_info.get(name).map(|b| b.width as usize).unwrap_or(1))
        .sum::<usize>();

    let total_combos = if total_bits >= usize::BITS as usize {
        usize::MAX
    } else {
        1usize << total_bits
    };
    let count = total_combos.min(max_combinations);

    let mut rows = Vec::new();
    for i in 0..count {
        let mut input_values = HashMap::new();
        let mut bit_offset = 0usize;

        for input_name in &inputs {
            let width = bus_info
                .get(input_name)
                .map(|b| b.width as usize)
                .unwrap_or(1);

            if width == 0 {
                input_values.insert(input_name.clone(), 0);
                continue;
            }

            let shift = total_bits.saturating_sub(bit_offset + width);
            let raw = if shift >= usize::BITS as usize {
                0
            } else {
                i >> shift
            };
            let mask = if width >= 64 {
                u64::MAX
            } else {
                (1_u64 << width) - 1
            };
            let value = (raw as u64) & mask;

            input_values.insert(input_name.clone(), value);
            bit_offset += width;
        }

        let output_values = runtime.evaluate(&input_values, true)?;
        let mut row = input_values;
        row.extend(output_values);
        rows.push(row);
    }

    Ok(rows)
}

fn print_truth_table(runtime: &RuntimeModule, rows: &[HashMap<String, u64>]) {
    if rows.is_empty() {
        println!("No truth table rows");
        return;
    }

    let info = runtime.info();
    let input_headers = info.inputs.clone();
    let output_headers = info.outputs.clone();

    println!("\nTruth Table:");
    println!(
        "{} | {}",
        input_headers
            .iter()
            .map(|h| format!("{:>8}", h))
            .collect::<Vec<_>>()
            .join(" "),
        output_headers
            .iter()
            .map(|h| format!("{:>8}", h))
            .collect::<Vec<_>>()
            .join(" ")
    );

    for row in rows {
        let lhs = input_headers
            .iter()
            .map(|k| format!("{:>8}", row.get(k).copied().unwrap_or(0)))
            .collect::<Vec<_>>()
            .join(" ");
        let rhs = output_headers
            .iter()
            .map(|k| format!("{:>8}", row.get(k).copied().unwrap_or(0)))
            .collect::<Vec<_>>()
            .join(" ");
        println!("{} | {}", lhs, rhs);
    }
}
