//! What parsing Markdown and publishing it as a prose document cost. Run
//! alone on fw16, comparing the same optimized build profile and inputs: the
//! allocator's accounting is process-wide.
use super::*;
use markdown::Content;
#[cfg(not(feature = "integrated-browser"))]
use markdown::{Item, Text, census};
use prose_document::Data;
use std::time::Instant;

#[cfg(not(feature = "integrated-browser"))]
#[test]
#[ignore = "fw16 parser/publication live-heap census; run alone"]
fn parsed_prose_heap_cost() {
    // Initialize parser-wide lazy state outside each ownership measurement.
    drop(Content::parse(
        "A measured **plain** paragraph with `code`.\n\n",
    ));
    let atom = "A measured **plain** paragraph with `code`.\n\n";
    let mut large = atom.repeat((1024 * 1024usize).div_ceil(atom.len()));
    large.truncate(1024 * 1024);
    let inputs = [
        ("128 styled paragraphs", atom.repeat(128)),
        ("2048 styled paragraphs", atom.repeat(2048)),
        ("1 MiB styled paragraphs", large),
        ("1 MiB single paragraph", "x".repeat(1024 * 1024)),
        (
            "1 MiB single fence",
            format!("```text\n{}\n```\n", "code line\n".repeat(104858)),
        ),
    ];
    for (name, input) in inputs {
        crate::test_heap::start();
        let content = Content::parse(&input);
        let parsed = crate::test_heap::live();
        let nodes = content.items().len();
        let item_capacity = census::item_capacity(&content);
        let (spans, span_capacity) = content
            .items()
            .iter()
            .filter_map(|item| match item {
                Item::Paragraph(text) | Item::Heading(_, text) => Some(text),
                _ => None,
            })
            .map(census::spans)
            .fold((0, 0), |(count, capacity), (spans, runs)| {
                (count + spans, capacity + runs)
            });
        let publication = Data::snapshot(&content);
        let both = crate::test_heap::live();
        drop(content);
        let published = crate::test_heap::live();
        drop(publication);
        let remaining = crate::test_heap::live();
        crate::test_heap::stop();
        eprintln!(
            "prose_heap name={name:?} input_bytes={} nodes={nodes} item_size={} text_size={} span_size={} item_capacity={item_capacity} spans={spans} span_capacity={span_capacity} parsed_bytes={parsed} parsed_plus_publication_bytes={both} publication_alone_bytes={published} remaining_bytes={remaining}",
            input.len(),
            std::mem::size_of::<Item>(),
            std::mem::size_of::<Text>(),
            census::RUN_SIZE,
        );
        assert_eq!(remaining, 0, "the census retained part of {name}");
    }
}

fn thread_cpu() -> f64 {
    let mut value = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime writes only the live timespec.
    assert_eq!(
        unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut value) },
        0
    );
    value.tv_sec as f64 + value.tv_nsec as f64 / 1e9
}

#[test]
#[ignore = "fw16 paragraph construction and plain-stream throughput"]
fn paragraph_storage_throughput() {
    let styled = "A measured **plain** paragraph with `code`.\n\n";
    let styled = styled.repeat((1024 * 1024usize).div_ceil(styled.len()));
    let styled = &styled[..1024 * 1024];
    let plain = "x".repeat(1024 * 1024);
    for workload in ["styled publication", "plain publication", "plain stream"] {
        let mut cpu = Vec::new();
        let mut wall = Vec::new();
        for sample in 0..10 {
            let started = Instant::now();
            let cpu_start = thread_cpu();
            let content = if workload == "plain stream" {
                let mut content = Content::new();
                for chunk in plain.as_bytes().chunks(256) {
                    content.push_str(std::str::from_utf8(chunk).unwrap());
                }
                content
            } else {
                Content::parse(if workload == "styled publication" {
                    styled
                } else {
                    &plain
                })
            };
            let publication = Data::snapshot(&content);
            std::hint::black_box(&publication);
            drop(publication);
            drop(content);
            let elapsed_cpu = 1000. * (thread_cpu() - cpu_start);
            if sample != 0 {
                cpu.push(elapsed_cpu);
                wall.push(1000. * started.elapsed().as_secs_f64());
            }
        }
        cpu.sort_by(f64::total_cmp);
        wall.sort_by(f64::total_cmp);
        eprintln!(
            "paragraph_storage_cost workload={workload:?} bytes=1048576 samples=9 cpu_median_ms={:.3} cpu_max_ms={:.3} wall_median_ms={:.3}",
            cpu[4], cpu[8], wall[4]
        );
    }
}
