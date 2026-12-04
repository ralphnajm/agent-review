//! Run on its own: a parallel test spawning Git can fork with the lock's
//! descriptor open, keeping the lock held until the child execs.

use ar_store::instance::{Instance, claim};

#[test]
fn a_second_instance_finds_the_first_and_its_process() {
    let runtime_dir = tempfile::tempdir().unwrap();
    let Instance::First(lock) = claim(runtime_dir.path()).unwrap() else { panic!("the first claim should win") };
    let Instance::Running { pid } = claim(runtime_dir.path()).unwrap() else { panic!("the lock should be held") };
    assert_eq!(pid, Some(std::process::id()));
    drop(lock);
    assert!(matches!(claim(runtime_dir.path()).unwrap(), Instance::First(_)), "a released lock is free again");
}
