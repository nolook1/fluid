// SPDX-License-Identifier: MPL-2.0
//! An interface with an operation of more than four arguments still
//! compiles: the fused path refuses it, the message path carries it.

rt::interface! {
    pub trait Wide, client WideClient, serve serve_wide {
        1 Idempotent fn six(a, b, c, d, e, f);
        2 Idempotent fn two(a, b);
    }
}

struct S;

impl Wide for S {
    fn six(&mut self, a: u64, b: u64, c: u64, d: u64, e: u64, f: u64) -> Result<u64, u64> {
        Ok(a + b + c + d + e + f)
    }
    fn two(&mut self, a: u64, b: u64) -> Result<u64, u64> {
        Ok(a * b)
    }
}

#[test]
fn wide_operations_compile() {
    let _ = serve_wide::<S> as fn(&mut S, u64, u64) -> !;
    assert_eq!(S.six(1, 2, 3, 4, 5, 6), Ok(21));
    assert_eq!(S.two(3, 4), Ok(12));
}
