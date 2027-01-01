//! The parts of a running VM that its CPUs share.

use crate::clock::{self, Pauser};
use crate::acpi;
use crate::cpu::Vcpu;
use crate::devices::flash::Flash;
use crate::devices::fw_cfg::FwCfg;
use crate::devices::ioapic::{self, IoApic};
use crate::devices::pci::{Msi, MsiSink, PciBus};
use crate::devices::pic::Pic;
use crate::devices::pit::Pit;
use crate::devices::ps2::{Ps2Controller, Ps2Keyboard};
use crate::devices::rtc::{Rtc, Ticker};
use crate::devices::serial::SerialConsole;
use crate::devices::sound_blaster::SoundBlaster;
use crate::devices::tpm::Tpm;
use crate::devices::vmware::HostClocks;
use crate::memory::GuestMemory;
use crate::wake::{Alarm, WakeQueue, Waker};
use crate::watch::{self, BiosWords, Doing, Trouble, Watch};
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};
use windows::Win32::System::Hypervisor::*;

/// `WakeQueue` source for keyboard input to the serial or PS/2 port. Lower ones are PCI devices.
pub const LEGACY_SOURCE: usize = 31;
/// The same for the timer of old PCs
const TIMER_SOURCE: usize = 30;
/// The same for the sound card of old PCs
pub const SOUND_SOURCE: usize = 29;
const SERIAL_PORTS: std::ops::RangeInclusive<u16> = 0x3F8..=0x3FF;
const SERIAL_IRQ: usize = 4;
const KEYBOARD_IRQ: usize = 1;
const CLOCK_IRQ: usize = 8;
const TIMER_IRQ: usize = 0;
/// Switches between the memory of the first PCs and all of it, which is always there here
const A20_PORT: u16 = 0x92;
/// Port for the firmware's messages
const DEBUG_PORT: u16 = 0x402;
const PM_TIMER_HZ: u128 = 3_579_545;

/// How long an interrupt may wait for a CPU that sleeps
const SOON: Duration = Duration::from_millis(1);

/// Why a VM stopped.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Exit {
    Reboot,
    PowerOff,
    /// It did something that is not supported.
    Failed,
}

/// Hears of trouble while the machine runs. It must return soon.
pub type TroubleSink = Box<dyn Fn(Trouble) + Send + Sync>;

pub struct Machine<'a> {
    pub memory: &'a GuestMemory,
    pub clocks: &'a HostClocks,
    pci: &'a PciBus,
    firmware: Option<FirmwareDevices<'a>>,
    legacy: Mutex<LegacyDevices>,
    ticker: Arc<Ticker>,
    wake_queue: &'a Arc<WakeQueue>,
    device_queues: &'a [Arc<WakeQueue>],
    started: Instant,
    /// The ACPI events the guest wants to hear of
    pm1_enable: AtomicU16,
    stopping: AtomicBool,
    exit: OnceLock<Exit>,
    /// What went wrong, in words for the user
    failure: OnceLock<String>,
    watch: Watch,
    bios_words: Mutex<BiosWords>,
    on_trouble: Option<&'a TroubleSink>,
    pub pauser: &'a Pauser,
    /// Whether the old interrupt controller wants to interrupt the first CPU, if there is one
    old_request: Option<Arc<AtomicBool>>,
}

/// What only a machine with firmware has.
pub struct FirmwareDevices<'a> {
    /// The chip with UEFI firmware. A BIOS is in memory.
    pub flash: Option<&'a Mutex<Flash>>,
    pub config: Mutex<FwCfg>,
    pub keyboard: &'a Ps2Keyboard,
    pub sound: Option<&'a Mutex<SoundBlaster>>,
    pub tpm: Option<&'a Mutex<Tpm>>,
}

/// Rarely used devices, all behind one lock.
struct LegacyDevices {
    ioapic: Arc<Mutex<IoApic>>,
    serial: SerialConsole,
    rtc: Rtc,
    keyboard: Option<Ps2Controller>,
    timer: Option<OldTimer>,
}

struct OldTimer {
    pit: Pit,
    alarm: Alarm,
}

impl LegacyDevices {
    fn update_serial_irq(&mut self) {
        self.ioapic.lock().unwrap().set_old_line(SERIAL_IRQ, self.serial.has_pending_irq());
    }

    fn update_clock_irq(&mut self) {
        self.ioapic.lock().unwrap().set_old_line(CLOCK_IRQ, self.rtc.wants_interrupt());
    }

    fn update_keyboard_irq(&mut self) {
        if let Some(keyboard) = &self.keyboard {
            // Each byte needs its own edge.
            let mut ioapic = self.ioapic.lock().unwrap();
            ioapic.set_old_line(KEYBOARD_IRQ, false);
            ioapic.set_old_line(KEYBOARD_IRQ, keyboard.wants_interrupt());
        }
    }
}

impl LegacyDevices {
    /// Interrupts if the old timer is due, and waits for the next time.
    fn update_timer(&mut self) {
        let Some(OldTimer { pit, alarm }) = &mut self.timer else { return };
        if pit.is_due(clock::now()) {
            let mut ioapic = self.ioapic.lock().unwrap();
            ioapic.set_old_line(TIMER_IRQ, true);
            ioapic.set_old_line(TIMER_IRQ, false);
        }
        if let Some(next) = pit.next() {
            alarm.set(next);
        }
        if self.ioapic.lock().unwrap().old.as_ref().is_some_and(|old| old.remind()) {
            alarm.set(clock::now() + SOON);
        }
    }
}

/// Stops the whole VM when a CPU's thread ends, even by a panic.
struct StopOnExit<'a> {
    machine: &'a Machine<'a>,
    vcpus: &'a [Vcpu],
}

impl Drop for StopOnExit<'_> {
    fn drop(&mut self) {
        self.machine.stopping.store(true, Ordering::Release);
        self.machine.wake_queue.stop();
        self.machine.ticker.stop();
        self.machine.watch.stop();
        self.machine.pauser.end();
        self.machine.device_queues.iter().for_each(|queue| queue.stop());
        for vcpu in self.vcpus {
            vcpu.cancel();
        }
    }
}

/// Returns a function that delivers message-signalled interrupts to the CPUs of `partition`.
pub fn interrupt_sink(partition: WHV_PARTITION_HANDLE) -> MsiSink {
    Arc::new(move |msi: &Msi| {
        let delivery_mode = ((msi.data >> 8) & 7) as u64;
        let logical_destination = ((msi.address >> 2) & 1) as u64;
        let level_triggered = ((msi.data >> 15) & 1) as u64;
        let control = WHV_INTERRUPT_CONTROL {
            _bitfield: delivery_mode | logical_destination << 8 | level_triggered << 12,
            Destination: (msi.address >> 12) & 0xFF,
            Vector: msi.data & 0xFF,
        };
        let size = std::mem::size_of::<WHV_INTERRUPT_CONTROL>() as u32;
        if let Err(e) = unsafe { WHvRequestInterrupt(partition, &control, size) } {
            eprintln!(
                "[AetherVM] Interrupt {:#x} to {:#x} was refused: {e}",
                msi.data, msi.address
            );
        }
    })
}

impl<'a> Machine<'a> {
    pub fn new(
        memory: &'a GuestMemory,
        pci: &'a PciBus,
        clocks: &'a HostClocks,
        wake_queue: &'a Arc<WakeQueue>,
        device_queues: &'a [Arc<WakeQueue>],
        firmware: Option<FirmwareDevices<'a>>,
        cpu_count: usize,
        on_trouble: Option<&'a TroubleSink>,
        pauser: &'a Pauser,
    ) -> Self {
        let old_request = pci.io_apic().lock().unwrap().old.as_ref().map(|old| old.request());
        let timer = old_request.as_ref().map(|_| OldTimer {
            pit: Pit::new(),
            alarm: Alarm::new(Waker::new(wake_queue, TIMER_SOURCE)),
        });
        let legacy = LegacyDevices {
            timer,
            ioapic: pci.io_apic(),
            serial: SerialConsole::new(Waker::new(wake_queue, LEGACY_SOURCE)),
            rtc: Rtc::default(),
            keyboard: firmware.as_ref().map(|firmware| Ps2Controller::new(firmware.keyboard)),
        };
        Self {
            memory,
            clocks,
            pci,
            firmware,
            ticker: legacy.rtc.ticker(),
            legacy: Mutex::new(legacy),
            wake_queue,
            device_queues,
            started: clock::now(),
            pm1_enable: AtomicU16::new(0),
            stopping: AtomicBool::new(false),
            exit: OnceLock::new(),
            failure: OnceLock::new(),
            watch: Watch::new(cpu_count),
            bios_words: Mutex::default(),
            on_trouble,
            pauser,
            old_request,
        }
    }

    /// Whether the old interrupt controller wants to interrupt the first CPU.
    pub fn has_old_interrupt(&self) -> bool {
        self.old_request.as_ref().is_some_and(|request| request.load(Ordering::Acquire))
    }

    /// Wakes the first CPU soon if it has not taken the interrupt by then. A CPU that goes to sleep
    /// does not tell that it can be interrupted now.
    pub fn look_again_soon(&self) {
        if let Some(timer) = &self.legacy.lock().unwrap().timer {
            timer.alarm.set(clock::now() + SOON);
        }
    }

    /// The first CPU takes that interrupt. Returns its vector.
    pub fn take_old_interrupt(&self) -> Option<u8> {
        self.pci.io_apic().lock().unwrap().old.as_mut().map(|old| old.use_pic(|pic| pic.take()))
    }

    /// Runs every CPU and every device queue on its own thread until the guest stops or a CPU
    /// fails.
    pub fn run(&self, vcpus: &[Vcpu]) -> windows::core::Result<()> {
        thread::scope(|scope| {
            scope.spawn(|| self.serve(self.wake_queue));
            scope.spawn(|| {
                self.ticker.run(|| {
                    let mut legacy = self.legacy.lock().unwrap();
                    legacy.rtc.tick();
                    legacy.update_clock_irq();
                })
            });
            if let Some(tell) = self.on_trouble {
                scope.spawn(move || {
                    let ask = || vcpus.iter().for_each(Vcpu::cancel);
                    let last_words = || self.bios_words.lock().unwrap().last();
                    self.watch.run(ask, last_words, |trouble| {
                        println!("\n[AetherVM] The machine cannot go on: {trouble:?}");
                        tell(trouble)
                    })
                });
            }
            for queue in self.device_queues {
                scope.spawn(|| self.serve(queue));
            }
            let threads: Vec<_> = vcpus
                .iter()
                .map(|vcpu| {
                    scope.spawn(move || {
                        let _stop = StopOnExit { machine: self, vcpus };
                        vcpu.run_loop(self)
                    })
                })
                .collect();
            threads.into_iter().map(|t| t.join().expect("CPU thread panicked")).collect()
        })
    }

    /// Notes why the guest stops. The first reason counts.
    pub fn set_exit(&self, exit: Exit) {
        let _ = self.exit.set(exit);
    }

    pub fn exit(&self) -> Exit {
        self.exit.get().copied().unwrap_or(Exit::Failed)
    }

    /// Notes what the machine did that is not supported.
    pub fn fail(&self, reason: String) {
        println!("\n[AetherVM] {reason}");
        let _ = self.failure.set(reason);
    }

    pub fn failure(&self) -> Option<String> {
        self.failure.get().cloned()
    }

    /// Whether the CPUs should tell what they do when they are interrupted.
    pub fn is_watched(&self) -> bool {
        self.on_trouble.is_some()
    }

    pub fn note_cpu(&self, cpu: u32, doing: Doing) {
        self.watch.answer(cpu as usize, doing);
    }

    /// Looks for the end of Linux in what it writes.
    fn read_line(&self, line: &str) {
        let Some((reason, tell)) = watch::kernel_panic(line).zip(self.on_trouble) else { return };
        if self.watch.is_first() {
            tell(Trouble::KernelPanic(reason.into()));
        }
    }

    pub fn stopping(&self) -> bool {
        self.stopping.load(Ordering::Acquire)
    }

    /// Handles the devices that ask for attention through `queue`.
    fn serve(&self, queue: &WakeQueue) {
        while let Some(sources) = queue.wait() {
            for source in (0..u32::BITS as usize).filter(|s| sources & (1 << s) != 0) {
                if source == TIMER_SOURCE && self.old_request.is_some() {
                    self.legacy.lock().unwrap().update_timer();
                } else if source == SOUND_SOURCE && self.old_sound().is_some() {
                    self.use_old_sound(|sound| sound.poll(self.memory));
                } else if source == LEGACY_SOURCE {
                    let mut legacy = self.legacy.lock().unwrap();
                    legacy.update_serial_irq();
                    legacy.update_keyboard_irq();
                } else {
                    self.pci.poll(source, self.memory);
                }
            }
        }
    }

    /// A CPU has handled an interrupt that lasts as long as its line is high.
    pub fn end_of_interrupt(&self, vector: u8) {
        self.pci.io_apic().lock().unwrap().end_of_interrupt(vector);
    }

    fn tpm(&self) -> Option<&Mutex<Tpm>> {
        self.firmware.as_ref().and_then(|firmware| firmware.tpm)
    }

    pub fn mmio_read(&self, gpa: u64, size: u8) -> u64 {
        if let Some(offset) = ioapic_offset(gpa) {
            return self.pci.io_apic().lock().unwrap().read(offset) as u64;
        }
        if let Some((offset, tpm)) = Tpm::offset(gpa).zip(self.tpm()) {
            return tpm.lock().unwrap().read(offset, size);
        }
        if let Some(flash) = self.firmware.as_ref().and_then(|firmware| firmware.flash) {
            let flash = flash.lock().unwrap();
            if flash.offset(gpa).is_some() {
                return flash.read();
            }
        }
        // Nothing decodes this address: the bus floats high.
        self.pci.mmio_read(gpa, size).unwrap_or(u64::MAX)
    }

    pub fn mmio_write(&self, gpa: u64, size: u8, val: u64) {
        if let Some(offset) = ioapic_offset(gpa) {
            return self.pci.io_apic().lock().unwrap().write(offset, val as u32);
        }
        if let Some((offset, tpm)) = Tpm::offset(gpa).zip(self.tpm()) {
            return tpm.lock().unwrap().write(offset, size, val);
        }
        if let Some(flash) = self.firmware.as_ref().and_then(|firmware| firmware.flash) {
            let mut flash = flash.lock().unwrap();
            if let Some(offset) = flash.offset(gpa) {
                return flash.write(self.memory, offset, val as u8);
            }
        }
        self.pci.mmio_write(gpa, size, val, self.memory)
    }

    /// The result covers `size` bytes; the rest of it is meaningless.
    pub fn io_read(&self, port: u16, size: u8) -> u32 {
        if SERIAL_PORTS.contains(&port) {
            let mut legacy = self.legacy.lock().unwrap();
            let val = legacy.serial.handle_io(port, false, 0);
            legacy.update_serial_irq();
            return 0xFFFF_FF00 | val as u32;
        }
        if PciBus::claims_port(port) {
            return self.pci.io_read(port, size);
        }
        if Rtc::claims_port(port) {
            let mut legacy = self.legacy.lock().unwrap();
            let val = legacy.rtc.io_read(port);
            legacy.update_clock_irq();
            return 0xFFFF_FF00 | val as u32;
        }
        if let Some(firmware) = &self.firmware {
            if FwCfg::claims_port(port) {
                return firmware.config.lock().unwrap().io_read(port);
            }
            if Ps2Controller::claims_port(port) {
                let mut legacy = self.legacy.lock().unwrap();
                let val = legacy.keyboard.as_mut().map_or(0xFF, |keyboard| keyboard.io_read(port));
                if port == Ps2Controller::DATA_PORT {
                    legacy.update_keyboard_irq();
                }
                return val as u32;
            }
            if port == DEBUG_PORT {
                return 0xE9; // Somebody listens
            }
            if self.old_request.is_some() {
                if let Some(val) = self.old_read(port) {
                    return val as u32;
                }
            }
        }
        match port {
            acpi::PM1_STATUS => {
                (self.pm1_enable.load(Ordering::Relaxed) as u32) << 16 // Nothing ever happens
            }
            acpi::PM1_ENABLE => self.pm1_enable.load(Ordering::Relaxed) as u32,
            acpi::PM1_CONTROL => 1, // ACPI PM1 control: SCI enabled
            acpi::PM_TIMER => {
                let nanos = clock::elapsed(self.started).as_nanos();
                (nanos * PM_TIMER_HZ / 1_000_000_000) as u32
            }
            _ => self.pci.read_port(port, size, self.memory).unwrap_or(u32::MAX),
        }
    }

    pub fn io_write(&self, port: u16, size: u8, val: u32) {
        if port == acpi::PM1_ENABLE {
            self.pm1_enable.store(val as u16, Ordering::Relaxed);
        } else if port == acpi::PM1_STATUS && size == 4 {
            self.pm1_enable.store((val >> 16) as u16, Ordering::Relaxed);
        } else if SERIAL_PORTS.contains(&port) {
            let mut legacy = self.legacy.lock().unwrap();
            legacy.serial.handle_io(port, true, val as u8);
            legacy.update_serial_irq();
            let line = legacy.serial.last_line.take();
            drop(legacy);
            line.iter().for_each(|line| self.read_line(line));
        } else if PciBus::claims_port(port) {
            self.pci.io_write(port, size, val);
        } else if Rtc::claims_port(port) {
            self.legacy.lock().unwrap().rtc.io_write(port, val as u8);
        } else if self.pci.write_port(port, size, val, self.memory) {
        } else if let Some(firmware) = &self.firmware {
            if FwCfg::claims_port(port) {
                firmware.config.lock().unwrap().io_write(port, val, self.memory);
            } else if Ps2Controller::claims_port(port) {
                let mut legacy = self.legacy.lock().unwrap();
                legacy.keyboard.iter_mut().for_each(|keyboard| keyboard.io_write(port, val as u8));
                legacy.update_keyboard_irq();
            } else if port == DEBUG_PORT {
                print!("{}", val as u8 as char);
                self.bios_words.lock().unwrap().push(val as u8);
            } else if self.old_request.is_some() {
                // Two 8-bit ports side by side can be written at once.
                for (port, val) in (port..).zip(val.to_le_bytes()).take(size as usize) {
                    self.old_write(port, val);
                }
            }
        }
    }

    fn old_sound(&self) -> Option<&Mutex<SoundBlaster>> {
        self.firmware.as_ref()?.sound
    }

    fn use_old_sound<T>(&self, access: impl FnOnce(&mut SoundBlaster) -> T) -> Option<T> {
        let mut sound = self.old_sound()?.lock().unwrap();
        let result = access(&mut sound);
        let io_apic = self.pci.io_apic();
        let mut io_apic = io_apic.lock().unwrap();
        for (line, high) in sound.lines() {
            io_apic.set_old_line(line, high);
        }
        Some(result)
    }

    /// Reads a port that only old PCs have.
    fn old_read(&self, port: u16) -> Option<u8> {
        if Pic::claims_port(port) {
            let ioapic = self.pci.io_apic();
            let mut ioapic = ioapic.lock().unwrap();
            return ioapic.old.as_mut().map(|old| old.use_pic(|pic| pic.io_read(port)));
        }
        if Pit::claims_port(port) {
            let mut legacy = self.legacy.lock().unwrap();
            return legacy.timer.as_mut().map(|timer| timer.pit.io_read(port, clock::now()));
        }
        if SoundBlaster::claims_port(port) {
            return self.use_old_sound(|sound| sound.read(port, self.memory));
        }
        (port == A20_PORT).then_some(2)
    }

    fn old_write(&self, port: u16, val: u8) {
        if Pic::claims_port(port) {
            if let Some(old) = &mut self.pci.io_apic().lock().unwrap().old {
                old.use_pic(|pic| pic.io_write(port, val));
            }
        } else if Pit::claims_port(port) {
            let mut legacy = self.legacy.lock().unwrap();
            if let Some(timer) = &mut legacy.timer {
                timer.pit.io_write(port, val, clock::now());
            }
            legacy.update_timer();
        } else if SoundBlaster::claims_port(port) {
            self.use_old_sound(|sound| sound.write(port, val, self.memory));
        }
    }

    /// Reads one port until `data` is full, as fast as possible. Returns false if that is not
    /// worth it for this port.
    pub fn io_read_often(&self, port: u16, size: u8, data: &mut [u8]) -> bool {
        self.pci.read_port_often(port, size, data)
    }

    pub fn io_write_often(&self, port: u16, size: u8, data: &[u8]) -> bool {
        self.pci.write_port_often(port, size, data, self.memory)
    }
}

fn ioapic_offset(gpa: u64) -> Option<u64> {
    gpa.checked_sub(ioapic::BASE).filter(|&offset| offset < ioapic::SIZE)
}
