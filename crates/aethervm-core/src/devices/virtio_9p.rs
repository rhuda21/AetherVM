use super::folder_9p::{Server, Shared};
use super::virtio_pci::VirtioDevice;
use super::virtqueue::Descriptor;
use crate::memory::GuestMemory;
use crate::wake::Waker;
use std::collections::HashMap;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::thread;

/// Under this name the machine finds the folder.
pub const TAG: &str = "shared";
const HAS_TAG: u64 = 1;
const LONGEST_MESSAGE: usize = 2 << 20;

struct Question {
    /// Changes when the driver starts anew
    round: u32,
    head: u16,
    message: Vec<u8>,
    most: usize,
}

struct Answer {
    round: u32,
    head: u16,
    message: Vec<u8>,
}

/// Lets Linux use a folder of this computer. The files are read and written on an own thread, as
/// that can take long.
pub struct Virtio9p {
    config: Vec<u8>,
    questions: Sender<Question>,
    answers: Receiver<Answer>,
    /// Where the answers go
    places: HashMap<u16, Vec<(u64, u32)>>,
    round: u32,
}

impl Virtio9p {
    pub fn new(shared: Shared, waker: Waker) -> Self {
        let (questions, to_answer) = channel::<Question>();
        let (answered, answers) = channel();
        thread::spawn(move || {
            let mut server = Server::new(shared.clone());
            let mut round = 0;
            for question in to_answer {
                if question.round != round {
                    (server, round) = (Server::new(shared.clone()), question.round);
                }
                let message = server.answer(&question.message, question.most);
                let answer = Answer { round, head: question.head, message };
                if answered.send(answer).is_err() {
                    break;
                }
                waker.wake();
            }
        });
        let config = [&(TAG.len() as u16).to_le_bytes(), TAG.as_bytes()].concat();
        Self { config, questions, answers, places: HashMap::new(), round: 0 }
    }
}

impl VirtioDevice for Virtio9p {
    fn device_type(&self) -> u16 {
        9
    }

    fn pci_class(&self) -> u32 {
        0x01_8000 // Some other storage
    }

    fn features(&self) -> u64 {
        HAS_TAG
    }

    fn config(&self) -> &[u8] {
        &self.config
    }

    fn queue_count(&self) -> usize {
        1
    }

    fn process(&mut self, _queue: usize, mem: &GuestMemory, head: u16, chain: &[Descriptor]) -> Option<u32> {
        let size = |writable: bool| {
            let parts = chain.iter().filter(|part| part.device_writable() == writable);
            parts.map(|part| part.len as usize).sum::<usize>()
        };
        if size(false) > LONGEST_MESSAGE {
            return Some(0);
        }
        let mut message = vec![0; size(false)];
        let mut rest = &mut message[..];
        for part in chain.iter().filter(|part| !part.device_writable()) {
            let (now, later) = rest.split_at_mut(part.len as usize);
            mem.read_bytes(part.addr as usize, now);
            rest = later;
        }
        let places = chain.iter().filter(|part| part.device_writable()).map(|part| (part.addr, part.len));
        self.places.insert(head, places.collect());
        let question = Question { round: self.round, head, message, most: size(true) };
        // Fails only if the thread has panicked.
        self.questions.send(question).is_err().then_some(0)
    }

    fn take_finished(&mut self, mem: &GuestMemory) -> Vec<(usize, u16, u32)> {
        let mut finished = Vec::new();
        for answer in self.answers.try_iter().filter(|answer| answer.round == self.round) {
            let mut rest = &answer.message[..];
            for (address, size) in self.places.remove(&answer.head).unwrap_or_default() {
                let (now, later) = rest.split_at(rest.len().min(size as usize));
                mem.write_bytes(address as usize, now);
                rest = later;
            }
            finished.push((0, answer.head, answer.message.len() as u32));
        }
        finished
    }

    fn reset(&mut self, _mem: &GuestMemory) {
        self.round = self.round.wrapping_add(1);
        self.places.clear();
    }
}
