mod tests {
    use arinsal_drv::check_io::*;
    use similar_asserts::assert_eq;
    use std::io::Write;
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    #[cfg(target_os = "linux")]
    #[test]
    fn fallback_nif_stop_calls_back_before_releasing_the_selection() {
        use arinsal_drv::NifSelectResource;

        struct Resource {
            count: AtomicUsize,
            events: mpsc::Sender<(bool, usize)>,
        }

        impl NifSelectResource for Resource {
            fn id(&self) -> usize {
                std::ptr::from_ref(self) as usize
            }

            fn type_name(&self) -> String {
                "check_io_test:fallback".into()
            }

            fn keep(&self) {
                self.count.fetch_add(1, Ordering::Relaxed);
            }

            fn release(&self) {
                let count = self.count.fetch_sub(1, Ordering::Relaxed) - 1;
                self.events.send((false, count)).unwrap();
            }

            fn stop(&self, _fd: i32, direct: bool) {
                self.events
                    .send((direct, self.count.load(Ordering::Relaxed)))
                    .unwrap();
            }

            fn log_error(&self, text: &str) {
                panic!("unexpected select error: {text}");
            }
        }

        let _node = crate::boot::test_node();
        // epoll rejects regular files and check-I/O adds the fd to the fallback set.
        let file = std::fs::File::open("/dev/null").unwrap();
        let fd = file.as_raw_fd();
        let (events, received) = mpsc::channel();
        let resource: Arc<dyn NifSelectResource> = Arc::new(Resource {
            count: AtomicUsize::new(0),
            events,
        });
        similar_asserts::assert_eq!(
            arinsal_drv::nif_select(Arc::clone(&resource), fd, 1, [None, None]),
            0
        );
        similar_asserts::assert_eq!(
            arinsal_drv::nif_select(resource, fd, 1 << 2, [None, None]) & 3,
            2
        );
        similar_asserts::assert_eq!(
            received.recv_timeout(Duration::from_secs(5)).unwrap(),
            (false, 1)
        );
        similar_asserts::assert_eq!(
            received.recv_timeout(Duration::from_secs(5)).unwrap(),
            (false, 0)
        );
        assert!(received.try_recv().is_err());
    }

    #[test]
    fn check_io_deselect_suppresses_delivery() {
        let _node = crate::boot::test_node();
        let used_fds = debug_info().used_fds;
        let (reader, mut writer) = UnixStream::pair().unwrap();
        let (tx, rx) = mpsc::channel();
        let registration = register(
            reader.as_raw_fd(),
            InterestSet {
                readable: true,
                writable: false,
            },
            move |_, event| {
                let _ = tx.send(event);
            },
        )
        .unwrap();
        deregister(registration);
        writer.write_all(b"x").unwrap();
        assert!(rx.recv_timeout(Duration::from_millis(30)).is_err());
        assert_eq!(debug_info().used_fds, used_fds);
    }

    #[test]
    fn check_io_stop_is_delivered_once() {
        let _node = crate::boot::test_node();
        let (reader, writer) = UnixStream::pair().unwrap();
        let (tx, rx) = mpsc::channel();
        let _registration = register(
            reader.as_raw_fd(),
            InterestSet {
                readable: true,
                writable: false,
            },
            move |_, event| {
                let _ = tx.send(event);
            },
        )
        .unwrap();
        drop(writer);
        let event = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(event.readable || event.closed || event.error);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn check_io_deregister_after_ready_is_idempotent() {
        let _node = crate::boot::test_node();
        let used_fds = debug_info().used_fds;
        let (reader, mut writer) = UnixStream::pair().unwrap();
        writer.write_all(b"x").unwrap();
        let (tx, rx) = mpsc::channel();
        let registration = register(
            reader.as_raw_fd(),
            InterestSet {
                readable: true,
                writable: false,
            },
            move |_, event| {
                let _ = tx.send(event);
            },
        )
        .unwrap();
        assert!(rx.recv_timeout(Duration::from_secs(2)).unwrap().readable);
        deregister(registration);
        assert_eq!(debug_info().used_fds, used_fds);
    }

    #[test]
    fn check_io_read_and_write_share_one_socket_registration() {
        let _node = crate::boot::test_node();
        let used_fds = debug_info().used_fds;
        let (reader, mut writer) = UnixStream::pair().unwrap();
        let (read_tx, read_rx) = mpsc::channel();
        let (write_tx, write_rx) = mpsc::channel();
        let fd = reader.as_raw_fd();
        let read_registration = register(
            fd,
            InterestSet {
                readable: true,
                writable: false,
            },
            move |_, ready| {
                let _ = read_tx.send(ready.readable);
            },
        )
        .unwrap();
        let write_registration = register(
            fd,
            InterestSet {
                readable: false,
                writable: true,
            },
            move |_, ready| {
                let _ = write_tx.send(ready.writable);
            },
        )
        .unwrap();
        assert!(write_rx.recv_timeout(Duration::from_secs(2)).unwrap());
        writer.write_all(b"x").unwrap();
        assert!(read_rx.recv_timeout(Duration::from_secs(2)).unwrap());
        deregister(read_registration);
        deregister(write_registration);
        assert_eq!(debug_info().used_fds, used_fds);
    }

    #[test]
    fn check_io_one_shot_callback_runs_after_poll_set_update() {
        let _node = crate::boot::test_node();
        let (reader, mut writer) = UnixStream::pair().unwrap();
        writer.write_all(b"x").unwrap();
        let fd = reader.as_raw_fd();
        let readable = InterestSet {
            readable: true,
            writable: false,
        };
        let (tx, rx) = mpsc::channel();
        let _registration = register(fd, readable, move |_, _| {
            let tx = tx.clone();
            let _ = tx.send(());
        })
        .unwrap();
        assert!(rx.recv_timeout(Duration::from_secs(5)).is_ok());
    }
}
