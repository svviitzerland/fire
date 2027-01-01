//! The first process in every VM: mounts the disks, then serves requests from the host.

#[cfg(target_os = "linux")]
mod agent;
#[cfg(target_os = "linux")]
mod boot;

#[cfg(target_os = "linux")]
fn main() {
    if let Err(error) = boot::mount_root() {
        boot::console(&format!("could not start the VM: {error}"));
        boot::power_off();
    }
    // The agent waits for its own children. Everything orphaned lands on this process instead, so
    // the two never take each other's exit codes.
    match unsafe { libc::fork() } {
        0 => {
            let error = agent::serve().unwrap_err();
            boot::console(&format!("the agent stopped: {error}"));
        }
        agent => loop {
            let pid = unsafe { libc::wait(std::ptr::null_mut()) };
            if pid == agent || pid < 0 {
                boot::power_off();
            }
        },
    }
}

#[cfg(not(target_os = "linux"))]
fn main() {}
