mod common;

use common::HelloWorld;
use mmap_sync::synchronizer::{Synchronizer, SynchronizerError};

fn main() -> Result<(), SynchronizerError> {
    // Initialize the Synchronizer
    let mut synchronizer = Synchronizer::new("/tmp/hello_world".as_ref());

    // Read data from shared memory (propagates errors instead of panicking
    // via `expect` when no writer has published yet)
    let data = unsafe { synchronizer.read::<HelloWorld>(false) }?;

    // Access fields of the struct
    println!("version: {} | messages: {:?}", data.version, data.messages);
    Ok(())
}
