//! The parts of a running VM that its CPUs share.

use crate::acpi;
use crate::cpu::Vcpu;
use crate::devices::flash::Flash;
use crate::devices::fw_cfg::FwCfg;
use crate::devices::ioapic::{self, IoApic};
use crate::devices::pci::{Msi, MsiSink, PciBus};
use crate::devices::ps2::{Ps2Controller, Ps2Keyboard};
use crate::devices::rtc::{Rtc, Ticker};
use crate::devices::serial::SerialConsole;
use crate::devices::vmware::HostClocks;
use crate::memory::GuestMemory;
use crate::wake::{WakeQueue, Waker};
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::Instant;
use windows::Win32::System::Hypervisor::*;

/// `WakeQueue` source for keyboard input to the serial or PS/2 port. Lower ones are PCI devices.
pub const LEGACY_SOURCE: usize = 31;
const SERIAL_PORTS: std::ops::RangeInclusive<u16> = 0x3F8..=0x3FF;
const SERIAL_IRQ: usize = 4;
const KEYBOARD_IRQ: usize = 1;
const CLOCK_IRQ: usize = 8;
/// Port for the firmware's messages
const DEBUG_PORT: u16 = 0x402;
const PM_TIMER_HZ: u128 = 3_579_545;

/// Why a VM stopped.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Exit {
    Reboot,
    PowerOff,
    /// It did something that is not supported.
    Failed,
}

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
}

/// What only a machine with firmware has.
pub struct FirmwareDevices<'a> {
    pub flash: &'a Mutex<Flash>,
    pub config: Mutex<FwCfg>,
    pub keyboard: &'a Ps2Keyboard,
}

/// Rarely used devices, all behind one lock.
struct LegacyDevices {
    ioapic: Arc<Mutex<IoApic>>,
    serial: SerialConsole,
    rtc: Rtc,
    keyboard: Option<Ps2Controller>,
}

impl LegacyDevices {
    fn update_serial_irq(&mut self) {
        self.ioapic.lock().unwrap().set_line(SERIAL_IRQ, self.serial.has_pending_irq());
    }

    fn update_clock_irq(&mut self) {
        self.ioapic.lock().unwrap().set_line(CLOCK_IRQ, self.rtc.wants_interrupt());
    }

    fn update_keyboard_irq(&mut self) {
        if let Some(keyboard) = &self.keyboard {
            // Each byte needs its own edge.
            let mut ioapic = self.ioapic.lock().unwrap();
            ioapic.set_line(KEYBOARD_IRQ, false);
            ioapic.set_line(KEYBOARD_IRQ, keyboard.wants_interrupt());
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
    ) -> Self {
        let legacy = LegacyDevices {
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
            started: Instant::now(),
            pm1_enable: AtomicU16::new(0),
            stopping: AtomicBool::new(false),
            exit: OnceLock::new(),
        }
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

    pub fn stopping(&self) -> bool {
        self.stopping.load(Ordering::Acquire)
    }

    /// Handles the devices that ask for attention through `queue`.
    fn serve(&self, queue: &WakeQueue) {
        while let Some(sources) = queue.wait() {
            for source in (0..u32::BITS as usize).filter(|s| sources & (1 << s) != 0) {
                if source == LEGACY_SOURCE {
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

    pub fn mmio_read(&self, gpa: u64, size: u8) -> u64 {
        if let Some(offset) = ioapic_offset(gpa) {
            return self.pci.io_apic().lock().unwrap().read(offset) as u64;
        }
        if let Some(firmware) = &self.firmware {
            let flash = firmware.flash.lock().unwrap();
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
        if let Some(firmware) = &self.firmware {
            let mut flash = firmware.flash.lock().unwrap();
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
        }
        match port {
            acpi::PM1_STATUS => {
                (self.pm1_enable.load(Ordering::Relaxed) as u32) << 16 // Nothing ever happens
            }
            acpi::PM1_ENABLE => self.pm1_enable.load(Ordering::Relaxed) as u32,
            acpi::PM1_CONTROL => 1, // ACPI PM1 control: SCI enabled
            acpi::PM_TIMER => {
                let nanos = self.started.elapsed().as_nanos();
                (nanos * PM_TIMER_HZ / 1_000_000_000) as u32
            }
            _ => self.pci.read_port(port, size).unwrap_or(u32::MAX),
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
            }
        }
    }
}

fn ioapic_offset(gpa: u64) -> Option<u64> {
    gpa.checked_sub(ioapic::BASE).filter(|&offset| offset < ioapic::SIZE)
}
