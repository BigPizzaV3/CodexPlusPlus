use super::*;
use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::time::Instant;

fn read_rollout_usage_tail(path: &Path) -> anyhow::Result<Vec<Value>> {
    usage_tail::read_rollout_usage_tail(path, File::open(path)?)
}

fn usage(output: u64) -> Value {
    json!({"type":"event_msg","payload":{"type":"token_count","info":{
        "last_token_usage":{"input_tokens":1000,"output_tokens":output}
    }}})
}

fn pad(file: &mut impl Write, count: usize) -> std::io::Result<()> {
    let filler = json!({"type":"response_item","payload":{
        "type":"message","content":[{"type":"input_text","text":"x".repeat(950)}]
    }}).to_string();
    for _ in 0..count {
        writeln!(file, "{filler}")?;
    }
    Ok(())
}

#[test]
#[ignore = "explicit CPU and wall time measurement for the live usage status line"]
fn repeated_live_usage_tail_resource_benchmark() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    for count in [1000, 8500] {
        let path = temp.path().join(format!("rollout-{count}.jsonl"));
        let mut writer = BufWriter::new(File::create(&path)?);
        pad(&mut writer, count)?;
        writeln!(writer, "{}", usage(1))?;
        writer.flush()?;
        let bytes = writer.get_ref().metadata()?.len();
        let measure = |expected| -> anyhow::Result<_> {
            let start = Instant::now();
            let result = read_rollout_usage_tail(&path)?;
            let elapsed = start.elapsed();
            assert_eq!(result.last().unwrap()["output_tokens"], expected);
            Ok(elapsed)
        };
        let cold = measure(1)?;
        let mut idle = (0..20).map(|_| measure(1)).collect::<anyhow::Result<Vec<_>>>()?;
        let mut active = Vec::new();
        writeln!(writer, "{}", json!({"type":"turn_context","payload":{"turn_id":"live"}}))?;
        for output in 2..=11 {
            writeln!(writer, "{}", usage(output))?;
            writer.flush()?;
            active.push(measure(output)?);
        }
        idle.sort();
        active.sort();
        eprintln!("live bytes={bytes} cold={cold:?} idle p50={:?} p95={:?} active p50={:?} max={:?}",
            idle[9], idle[18], active[4], active[9]);
    }
    Ok(())
}

#[test]
fn live_tail_handles_partial_rows_and_same_size_rewrites() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("rollout.jsonl");
    let mut file = File::create(&path)?;
    pad(&mut file, 300)?;
    let offset = file.stream_position()?;
    writeln!(file, "{}", usage(1))?;
    pad(&mut file, 600)?;
    let original = file.metadata()?;
    let read = || read_rollout_usage_tail(&path);
    let events = read()?;
    assert_eq!(events[0]["output_tokens"], 1);
    assert_eq!(read()?, events);
    file.seek(SeekFrom::Start(offset))?;
    writeln!(file, "{}", usage(2))?;
    assert_eq!(file.metadata()?.len(), original.len());
    file.set_modified(original.modified()?)?;
    assert_eq!(read()?[0]["output_tokens"], 2);

    file.seek(SeekFrom::End(0))?;
    let line = usage(3).to_string();
    write!(file, "{}", &line[..line.len() - 1])?;
    assert_eq!(read()?.len(), 1);
    write!(file, "}}")?;
    assert_eq!(read()?[1]["output_tokens"], 3);
    drop(file);
    fs::rename(&path, temp.path().join("old.jsonl"))?;
    assert!(read().is_err());
    fs::write(&path, usage(4).to_string())?;
    assert_eq!(read()?[0]["output_tokens"], 4);
    fs::write(&path, "")?;
    assert!(read()?.is_empty());
    Ok(())
}

#[test]
fn live_tail_eviction_preserves_independent_turns() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("rollout.jsonl");
    let mut writer = File::create(&path)?;
    for n in 1..=18 {
        writeln!(writer, "{}", usage(n))?;
    }
    writeln!(writer, "{}", json!({"type":"event_msg","payload":{"type":"turn_started"}}))?;
    for n in 19..=28 {
        writeln!(writer, "{}", usage(n))?;
    }
    writeln!(writer, "{}", json!({
        "type":"event_msg","payload":{"type":"turn_completed","turn_id":"later"}
    }))?;
    drop(writer);
    let events = read_rollout_usage_tail(&path)?;
    assert_eq!(events.len(), USAGE_TAIL_EVENT_LIMIT);
    assert_eq!(events[0]["output_tokens"], 5);
    assert!(events[..14].iter().all(|event| event.get("turn_id").is_none()));
    assert!(events[14..].iter().all(|event| event["turn_id"] == "later"));
    assert_eq!(read_rollout_usage_tail(&path)?, events);
    Ok(())
}

#[test]
fn compressed_tail_uses_the_decompressed_window_and_propagates_truncation() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let plain = temp.path().join("plain.jsonl");
    let compressed = temp.path().join("compressed.jsonl.zst");
    let mut bytes = Vec::new();
    writeln!(bytes, "{}", usage(10))?;
    pad(&mut bytes, 8500)?;
    writeln!(bytes, "{}", usage(20))?;
    pad(&mut bytes, 600)?;
    fs::write(&plain, &bytes)?;
    let encoded = zstd::encode_all(bytes.as_slice(), 1)?;
    fs::write(&compressed, &encoded)?;
    let expected = read_rollout_usage_tail(&plain)?;
    assert_eq!(expected.len(), 1);
    assert_eq!(expected[0]["output_tokens"], 20);
    assert_eq!(read_rollout_usage_tail(&compressed)?, expected);
    assert_eq!(read_rollout_usage_tail(&compressed)?, expected);
    fs::write(&compressed, &encoded[..encoded.len() - 1])?;
    assert!(read_rollout_usage_tail(&compressed).is_err());
    Ok(())
}

#[test]
fn complete_first_line_on_the_exact_window_boundary_is_preserved() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("boundary.jsonl");
    let prefix = b"ignored\n";
    let mut bytes = prefix.to_vec();
    writeln!(&mut bytes, "{}", usage(42))?;
    bytes.resize(prefix.len() + USAGE_TAIL_MAX_BYTES as usize, b' ');
    fs::write(&path, &bytes)?;
    let result = read_rollout_usage_tail(&path)?;
    assert_eq!(result.len(), 1);
    assert_eq!(result[0]["output_tokens"], 42);
    bytes[prefix.len() - 1] = b'x';
    fs::write(&path, bytes)?;
    assert!(read_rollout_usage_tail(&path)?.is_empty());
    Ok(())
}
