#[cfg(test)]
static PROBE_RETRIES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
#[test]
fn macos_pty_timing_probe() {
    use std::os::fd::{FromRawFd, OwnedFd};
    use std::ptr::null_mut;
    let opts = tty::Options {
        shell: Some(tty::Shell::new("/bin/sleep".into(), vec!["4".into()])),
        working_directory: None,
        drain_on_exit: true,
        env: Default::default(),
    };
    let size = window_size((80, 24));
    let mut held = Vec::new();
    let mut totals = [(0, 0); 2];
    for n in (16..=384).step_by(16) {
        while held.len() < n - 1 {
            let (mut a, mut b) = (-1, -1);
            unsafe {
                assert_eq!(libc::openpty(&mut a, &mut b, null_mut(), null_mut(), null_mut()), 0);
                held.push((OwnedFd::from_raw_fd(a), OwnedFd::from_raw_fd(b)));
            }
        }
        for i in 0..20 {
            let mode = (i + n / 16) % 2;
            let mut fd = -1;
            let pid = unsafe { libc::forkpty(&mut fd, null_mut(), null_mut(), null_mut()) };
            assert!(pid >= 0);
            let mut c = 1u8;
            if pid == 0 {
                unsafe {
                    libc::alarm(3);
                    for j in 3..(2 * n + 4) as i32 {
                        libc::close(j);
                    }
                    libc::write(1, (&c as *const u8).cast(), 1);
                    libc::read(0, (&mut c as *mut u8).cast(), 1);
                    libc::_exit(0);
                }
            }
            unsafe {
                assert_eq!(libc::read(fd, (&mut c as *mut u8).cast(), 1), 1);
                libc::close(fd);
            }
            let attempt = if mode == 0 { tty::new(&opts, size, 1) } else { open_pty(&opts, size, 1) };
            assert_eq!(unsafe { libc::waitpid(pid, null_mut(), 0) }, pid);
            totals[mode].0 += 1;
            match attempt {
                Ok(pty) => assert!(pty.child().id() > 1),
                Err(e) if e.raw_os_error() == Some(libc::ENXIO) => totals[mode].1 += 1,
                Err(e) => panic!("other error at {n}: {e}"),
            }
        }
        println!(
            "step={n} cumulative raw={:?} fixed={:?} retries={}",
            totals[0],
            totals[1],
            PROBE_RETRIES.load(std::sync::atomic::Ordering::Relaxed)
        );
    }
    assert_eq!(totals[1].1, 0);
}
