//! Scale coverage for bounded, input-linear complexity analysis state.
//!
//! A wide but flat document should be analysed in linear time and space, while a compact document
//! whose fragment expansion copies far more state than it contains must still be rejected before
//! allocating much.

use std::{
    alloc::{GlobalAlloc, Layout, System},
    fmt::Write as _,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use gql::{
    Field, Object, ObjectType, Schema, TypeRef,
    complexity::{Complexity, ComplexityOptions, analyze},
    prepared::PreparedQuery,
};

struct CountingAllocator;

static CURRENT: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
/// Every test in this binary allocates heavily, so they take turns and never pollute a peak
/// measurement.
static TEST_LOCK: Mutex<()> = Mutex::new(());

fn allocated(size: usize) {
    let current = CURRENT.fetch_add(size, Ordering::Relaxed) + size;
    let mut peak = PEAK.load(Ordering::Relaxed);
    while current > peak {
        match PEAK.compare_exchange_weak(peak, current, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break,
            Err(observed) => peak = observed,
        }
    }
}

fn deallocated(size: usize) {
    CURRENT.fetch_sub(size, Ordering::Relaxed);
}

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let pointer = unsafe { System.alloc(layout) };
        if !pointer.is_null() {
            allocated(layout.size());
        }
        pointer
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        unsafe { System.dealloc(pointer, layout) };
        deallocated(layout.size());
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let new_pointer = unsafe { System.realloc(pointer, layout, new_size) };
        if !new_pointer.is_null() {
            deallocated(layout.size());
            allocated(new_size);
        }
        new_pointer
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

const MAX_PEAK_GROWTH: usize = 8 * 1024 * 1024;
const WIDE_FIELDS: usize = 50_000;
const TIME_BOUND: Duration = Duration::from_secs(5);

fn schema() -> Schema {
    let node = ObjectType::new("Node").field(Field::new("value", TypeRef::string()));
    let query = ObjectType::new("Query")
        .field(Field::new("x", TypeRef::string()))
        .field(Field::new("node", TypeRef::named("Node")));
    let mut builder = Schema::builder();
    builder.add_type(node.into());
    builder.add_type(query.into());
    builder.query("Query").build().expect("valid schema")
}

fn wide_source(fields: usize) -> String {
    let mut source = String::with_capacity(fields * 12 + 4);
    source.push_str("{ ");
    for field in 0..fields {
        write!(source, "a{field}: x ").expect("writing to a String");
    }
    source.push('}');
    source
}

fn fragment_doubling_source(levels: usize) -> String {
    let mut source = String::from("fragment F0 on Query { node { value } }\n");
    for level in 1..=levels {
        writeln!(
            source,
            "fragment F{level} on Query {{ ...F{} ...F{} }}",
            level - 1,
            level - 1
        )
        .expect("writing to a String");
    }
    writeln!(source, "query Q {{ ...F{levels} }}").expect("writing to a String");
    source
}

fn repeated_spread_source(spreads: usize) -> String {
    let mut source = String::from("fragment F on Query { node { value } }\nquery Q {");
    for _ in 0..spreads {
        source.push_str(" ...F");
    }
    source.push_str(" }\n");
    source
}

#[test]
fn wide_flat_document_is_analysed_in_linear_time() {
    let _guard = TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let schema = schema();
    let source = wide_source(WIDE_FIELDS);
    assert!(
        source.len() < 1024 * 1024,
        "fixture must fit the default body cap"
    );

    let started = Instant::now();
    let document = gql::parser::parse_query(&source).expect("valid query");
    let complexity = analyze(
        &schema,
        &document,
        None,
        &Object::new(),
        &ComplexityOptions::default(),
    )
    .expect("a wide flat document is input-linear and must be accepted");
    let elapsed = started.elapsed();

    assert_eq!(
        complexity,
        Complexity {
            cost: WIDE_FIELDS as u32,
            depth: 1,
            breadth: WIDE_FIELDS,
        }
    );
    assert!(
        elapsed < TIME_BOUND,
        "analysing {WIDE_FIELDS} aliases took {elapsed:?}"
    );
}

#[test]
fn wide_flat_document_prepares_in_linear_time() {
    let _guard = TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let schema = schema();
    let source = wide_source(WIDE_FIELDS);

    let started = Instant::now();
    let prepared = PreparedQuery::new(&schema, "wide", &source, None)
        .expect("a wide flat document must prepare successfully");
    let elapsed = started.elapsed();

    drop(prepared);
    assert!(
        elapsed < TIME_BOUND,
        "preparing {WIDE_FIELDS} aliases took {elapsed:?}"
    );
}

#[test]
fn exponential_fragment_doubling_stays_bounded() {
    let _guard = TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let schema = schema();
    let source = fragment_doubling_source(20);
    assert!(
        source.len() < 4096,
        "fixture must stay compact: {}",
        source.len()
    );

    let baseline = CURRENT.load(Ordering::Relaxed);
    PEAK.store(baseline, Ordering::Relaxed);
    let document = gql::parser::parse_query(&source).expect("valid query");
    let error = analyze(
        &schema,
        &document,
        None,
        &Object::new(),
        &ComplexityOptions {
            max_complexity: 1,
            ..ComplexityOptions::default()
        },
    )
    .expect_err("fragment doubling must still be rejected");
    let growth = PEAK.load(Ordering::Relaxed).saturating_sub(baseline);

    assert!(!error.message().is_empty());
    assert!(
        growth < MAX_PEAK_GROWTH,
        "a {}-byte document allocated {growth} bytes before rejection",
        source.len()
    );
}

#[test]
fn repeated_small_fragment_still_merges_to_one_selection() {
    let _guard = TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let schema = schema();
    let source = repeated_spread_source(1_000);
    let document = gql::parser::parse_query(&source).expect("valid query");

    let complexity = analyze(
        &schema,
        &document,
        None,
        &Object::new(),
        &ComplexityOptions::default(),
    )
    .expect("a fragment spread many times is still a small merged result");

    assert_eq!(
        complexity,
        Complexity {
            cost: 2,
            depth: 2,
            breadth: 1,
        }
    );
}
