//! Separate CEF subprocess executable for the #5557 item 3 comparison: it
//! links only CEF, so the renderer, GPU and utility processes don't exec the
//! application binary.

use cef::{args::Args, *};

fn main() -> std::process::ExitCode {
    let _ = api_hash(sys::CEF_API_VERSION_LAST, 0);
    let args = Args::new();
    let ret = execute_process(Some(args.as_main_args()), None::<&mut App>, std::ptr::null_mut());
    (ret.max(0) as u8).into()
}
