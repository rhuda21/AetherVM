//! The connections from programs in the machine to the shared folder. AetherVM Tools takes them on
//! a port in the machine and passes the bytes on. Each has a thread here, which answers as a web
//! folder.

pub use super::web_folder::SharedFolder;
use super::web_folder::serve;
use std::collections::HashMap;
use std::io::{self, ErrorKind, Read, Write};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

/// How many bytes wait in each direction at most
const WAITING: usize = 1 << 20;
const MOST_LINKS: usize = 64;

#[derive(Default)]
struct Queues {
    from_machine: Vec<u8>,
    to_machine: Vec<u8>,
    /// Whether the thread has nothing to do until the machine sends something
    is_idle: bool,
    machine_left: bool,
    server_left: bool,
}

#[derive(Default)]
struct Link {
    queues: Mutex<Queues>,
    changed: Condvar,
}

/// The server's end of a connection
struct ServerEnd(Arc<Link>);

impl Read for ServerEnd {
    fn read(&mut self, data: &mut [u8]) -> io::Result<usize> {
        let mut queues = self.0.queues.lock().unwrap();
        while queues.from_machine.is_empty() && !queues.machine_left {
            queues.is_idle = true;
            queues = self.0.changed.wait(queues).unwrap();
        }
        queues.is_idle = false;
        let count = data.len().min(queues.from_machine.len());
        data[..count].copy_from_slice(&queues.from_machine[..count]);
        queues.from_machine.drain(..count);
        Ok(count)
    }
}

impl Write for ServerEnd {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let mut queues = self.0.queues.lock().unwrap();
        while queues.to_machine.len() >= WAITING && !queues.machine_left {
            queues = self.0.changed.wait(queues).unwrap();
        }
        if queues.machine_left {
            return Err(ErrorKind::BrokenPipe.into());
        }
        let count = data.len().min(WAITING - queues.to_machine.len());
        queues.to_machine.extend(&data[..count]);
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for ServerEnd {
    fn drop(&mut self) {
        self.0.queues.lock().unwrap().server_left = true;
    }
}

/// What the machine gets to hear about a connection
#[derive(Debug, PartialEq)]
pub enum News {
    /// This many bytes were taken.
    Bytes(usize),
    /// The answer is not ready yet.
    Wait,
    /// Nothing comes until the machine asks for something.
    Idle,
    /// The machine's memory could not be reached.
    Unreachable,
    End,
}

/// Everything about the shared folder
#[derive(Default)]
pub struct Sharing {
    shared: Arc<Mutex<Option<SharedFolder>>>,
    links: HashMap<u16, Arc<Link>>,
    last: u16,
}

impl Sharing {
    /// Shares another folder, or none. That counts at once, for open connections too.
    pub fn share(&self, folder: Option<SharedFolder>) {
        *self.shared.lock().unwrap() = folder;
    }

    /// The name of the folder, if there is one.
    pub fn name(&self) -> Option<String> {
        self.shared.lock().unwrap().as_ref().map(SharedFolder::name)
    }

    /// Starts a connection and returns its number, or nothing if there are too many.
    pub fn connect(&mut self) -> Option<u16> {
        if self.links.len() >= MOST_LINKS {
            return None;
        }
        while self.last == 0 || self.links.contains_key(&self.last) {
            self.last = self.last.wrapping_add(1);
        }
        let link = Arc::new(Link::default());
        let (end, shared) = (ServerEnd(Arc::clone(&link)), Arc::clone(&self.shared));
        let started = thread::Builder::new().name("shared folder".into()).spawn(move || {
            // An error only means that the connection ended in the middle of something.
            let _ = serve(end, || shared.lock().unwrap().clone());
        });
        started.ok()?;
        self.links.insert(self.last, link);
        Some(self.last)
    }

    /// Takes bytes from the machine, all or none.
    pub fn send(&self, link: u16, size: usize, read: impl FnOnce(&mut [u8]) -> bool) -> News {
        let Some(link) = self.links.get(&link) else { return News::End };
        let mut queues = link.queues.lock().unwrap();
        if queues.server_left {
            return News::End;
        }
        let before = queues.from_machine.len();
        if before > 0 && before + size > WAITING {
            return News::Wait;
        }
        queues.from_machine.resize(before + size, 0);
        if !read(&mut queues.from_machine[before..]) {
            queues.from_machine.truncate(before);
            return News::Unreachable;
        }
        queues.is_idle = false;
        link.changed.notify_all();
        News::Bytes(size)
    }

    /// Gives up to `size` bytes to the machine.
    pub fn receive(&self, link: u16, size: usize, write: impl FnOnce(&[u8]) -> bool) -> News {
        let Some(link) = self.links.get(&link) else { return News::End };
        let mut queues = link.queues.lock().unwrap();
        let count = size.min(queues.to_machine.len());
        if count == 0 {
            return match () {
                _ if queues.server_left => News::End,
                _ if queues.is_idle => News::Idle,
                _ => News::Wait,
            };
        }
        if !write(&queues.to_machine[..count]) {
            return News::Unreachable;
        }
        queues.to_machine.drain(..count);
        link.changed.notify_all();
        News::Bytes(count)
    }

    pub fn disconnect(&mut self, link: u16) {
        if let Some(link) = self.links.remove(&link) {
            link.queues.lock().unwrap().machine_left = true;
            link.changed.notify_all();
        }
    }

    pub fn disconnect_all(&mut self) {
        let links: Vec<_> = self.links.keys().copied().collect();
        links.into_iter().for_each(|link| self.disconnect(link));
    }
}

impl Drop for Sharing {
    fn drop(&mut self) {
        self.disconnect_all();
    }
}
