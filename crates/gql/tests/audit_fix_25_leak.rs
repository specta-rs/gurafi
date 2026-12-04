//! Leak coverage for caught panic payload disposal (audit finding #25).
//!
//! Resolvers are isolated with `catch_unwind`, and an arbitrary payload is deliberately leaked
//! because its destructor may panic. The standard `String` payload produced by
//! `panic!("{formatted}")` has an infallible destructor, so isolation must reclaim it instead:
//! otherwise a panic with an input-derived message leaks once per request. This file is its own
//! test binary so it can install a counting global allocator; it holds a single test.

use std::{
    alloc::{GlobalAlloc, Layout, System},
    panic::{set_hook, take_hook},
    sync::atomic::{AtomicUsize, Ordering},
};

use futures::executor::block_on;
use gql::{ExecutionOptions, Field, ObjectType, PathSegment, Request, Schema, TypeRef, Value};

struct CountingAllocator;

static CURRENT: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let pointer = unsafe { System.alloc(layout) };
        if !pointer.is_null() {
            CURRENT.fetch_add(layout.size(), Ordering::Relaxed);
        }
        pointer
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        unsafe { System.dealloc(pointer, layout) };
        CURRENT.fetch_sub(layout.size(), Ordering::Relaxed);
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let new_pointer = unsafe { System.realloc(pointer, layout, new_size) };
        if !new_pointer.is_null() {
            CURRENT.fetch_sub(layout.size(), Ordering::Relaxed);
            CURRENT.fetch_add(new_size, Ordering::Relaxed);
        }
        new_pointer
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

const ITERATIONS: usize = 1_000;
/// Comfortably above 4 KiB, and large enough that leaking one payload per iteration would show up
/// far outside the allowance below.
const PAYLOAD_SIZE: usize = 8 * 1024;
/// Leaking every payload would cost `ITERATIONS * PAYLOAD_SIZE` (8 MiB) here.
const MAX_GROWTH: usize = 256 * 1024;

fn schema() -> Schema {
    const MESSAGE: &str = "input-derived panic payload ";
    let message = MESSAGE.repeat(PAYLOAD_SIZE / MESSAGE.len() + 1);
    Schema::builder()
        .object(
            ObjectType::new("Query").field(Field::new("boom", TypeRef::string()).resolve(
                move |_| {
                    let message = message.clone();
                    Box::pin(async move { panic!("{}", message) })
                },
            )),
        )
        .query("Query")
        .build()
        .expect("valid schema")
}

fn is_isolated(response: &gql::Response) -> bool {
    let [error] = response.errors.as_slice() else {
        return false;
    };
    error.message() == "Internal server error"
        && error
            .extensions()
            .and_then(|extensions| extensions.get("code"))
            .and_then(Value::as_str)
            == Some("INTERNAL_SERVER_ERROR")
        && error.path() == Some(&[PathSegment::field("boom")][..])
}

#[test]
fn formatted_panic_payload_is_reclaimed() {
    let schema = schema();
    let options = ExecutionOptions::default();

    let previous_hook = take_hook();
    set_hook(Box::new(|_| {}));

    let baseline = CURRENT.load(Ordering::Relaxed);
    let mut isolated = 0;
    for _ in 0..ITERATIONS {
        let response = block_on(gql::execute(&schema, Request::new("{ boom }"), &options));
        if is_isolated(&response) {
            isolated += 1;
        }
    }
    let growth = CURRENT.load(Ordering::Relaxed).saturating_sub(baseline);

    set_hook(previous_hook);

    assert_eq!(
        isolated, ITERATIONS,
        "every caught panic must still be one INTERNAL_SERVER_ERROR field error at the field path"
    );
    assert!(
        growth <= MAX_GROWTH,
        "reclaiming {ITERATIONS} formatted panic payloads grew live memory by {growth} bytes \
         (allowed {MAX_GROWTH}); String payloads are being leaked"
    );
}
