//! CEF subprocess executable, copied into the bundle's five helper apps.

use cef::{args::Args, *};

fn main() {
    let args = Args::new();
    let loader = library_loader::LibraryLoader::new(&std::env::current_exe().unwrap(), true);
    assert!(loader.load());
    let _ = api_hash(sys::CEF_API_VERSION_LAST, 0);
    execute_process(Some(args.as_main_args()), None::<&mut App>, std::ptr::null_mut());
}
