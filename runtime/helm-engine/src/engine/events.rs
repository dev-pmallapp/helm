//! Event queue, callbacks and tickable-device registration for `HelmEngine`.

use super::HelmEngine;
use crate::address_space::HelmAddressSpace;
use crate::session::Aarch64Core;
use crate::{
    ArmVirtTickableDevices, EngineCallbackEvent, TickableDeviceEvent, TickableDeviceHandle,
    ENGINE_EVENT_CALLBACK_CLASS, UART_RX_POLL_INTERVAL,
};
use helm_devices::{Device, TickableDevice};
use helm_event::{EventData, EventId, Tick};
use helm_hw_char::Pl011;
use helm_hw_rtc::Pl031;
use helm_platform::{PlatformQuirk, QuirkKey};
use helm_timing::TimingModel;
use std::any::Any;
use std::sync::{Arc, Mutex};

impl<T: TimingModel> HelmEngine<T> {
    pub fn post_callback_after<F>(&mut self, delay: Tick, callback: F) -> EventId
    where
        F: FnOnce(&mut HelmEngine<T>) + Send + 'static,
    {
        self.events.post_after(
            delay,
            ENGINE_EVENT_CALLBACK_CLASS,
            0,
            EngineCallbackEvent {
                callback: Box::new(callback),
            },
        )
    }

    pub fn post_callback_at<F>(&mut self, fire_at: Tick, callback: F) -> EventId
    where
        F: FnOnce(&mut HelmEngine<T>) + Send + 'static,
    {
        self.events.post_at(
            fire_at,
            ENGINE_EVENT_CALLBACK_CLASS,
            0,
            EngineCallbackEvent {
                callback: Box::new(callback),
            },
        )
    }

    pub fn post_event_after<D>(
        &mut self,
        delay: Tick,
        class_id: u32,
        owner_id: u64,
        data: D,
    ) -> EventId
    where
        D: Any + Send + 'static,
    {
        self.events.post_after(delay, class_id, owner_id, data)
    }

    pub fn post_event_at<D>(
        &mut self,
        fire_at: Tick,
        class_id: u32,
        owner_id: u64,
        data: D,
    ) -> EventId
    where
        D: Any + Send + 'static,
    {
        self.events.post_at(fire_at, class_id, owner_id, data)
    }

    pub fn register_event_handler<F>(&mut self, class_id: u32, handler: F)
    where
        F: FnMut(&mut HelmEngine<T>, u64, EventData) + Send + 'static,
    {
        self.event_handlers.insert(class_id, Box::new(handler));
    }

    pub fn allocate_event_class_id(&mut self) -> u32 {
        let class_id = self.next_event_class_id;
        self.next_event_class_id = self.next_event_class_id.saturating_add(1);
        if self.next_event_class_id == ENGINE_EVENT_CALLBACK_CLASS {
            self.next_event_class_id = 1;
        }
        class_id
    }

    pub fn register_event_handler_auto<F>(&mut self, handler: F) -> u32
    where
        F: FnMut(&mut HelmEngine<T>, u64, EventData) + Send + 'static,
    {
        let class_id = self.allocate_event_class_id();
        self.register_event_handler(class_id, handler);
        class_id
    }

    pub fn register_tickable_device_handler<D>(
        &mut self,
        sys_mem: Arc<Mutex<HelmAddressSpace>>,
    ) -> u32
    where
        D: Device + TickableDevice + 'static,
    {
        let class_id = self.allocate_event_class_id();
        self.register_event_handler(class_id, move |_engine, owner_id, data| {
            let EventData::Boxed(boxed) = data else {
                return;
            };
            let event = *boxed
                .downcast::<TickableDeviceEvent>()
                .expect("tickable device event payload must match TickableDeviceEvent");
            let mut sys = sys_mem.lock().expect("device event address space mutex poisoned");
            if sys
                .with_device_mut::<D, _>(event.device_idx, |dev| dev.tick(event.cycles))
                .is_none()
            {
                log::warn!(
                    "dropping tickable device event class_id={class_id} owner_id={owner_id} device_idx={}",
                    event.device_idx
                );
            }
        });
        class_id
    }

    pub fn register_system_tickable_device_handler<D>(&mut self) -> u32
    where
        D: Device + TickableDevice + 'static,
    {
        let class_id = self.allocate_event_class_id();
        self.register_event_handler(class_id, move |engine, owner_id, data| {
            let EventData::Boxed(boxed) = data else {
                return;
            };
            let event = *boxed
                .downcast::<TickableDeviceEvent>()
                .expect("tickable device event payload must match TickableDeviceEvent");
            let handled = engine.with_system_memory_mut(|sys| {
                sys.with_device_mut::<D, _>(event.device_idx, |dev| dev.tick(event.cycles))
            });

            match handled.flatten() {
                Some(()) => {}
                None => {
                    log::warn!(
                        "dropping system tickable device event class_id={class_id} owner_id={owner_id} device_idx={}",
                        event.device_idx
                    );
                }
            }
        });
        class_id
    }

    /// Whether the arm-virt console UART's receive FIFO is empty.
    ///
    /// `None` when no arm-virt board is installed.
    pub fn uart_is_rx_empty(&self) -> Option<bool> {
        let uart_idx = {
            let machine = self.session.aarch64().and_then(Aarch64Core::machine)?;
            machine.devs.uart_idx
        };
        self.with_system_memory(|sys| sys.device_as::<Pl011>(uart_idx).map(Pl011::is_rx_empty))?
    }

    /// Total bytes the guest has read out of the arm-virt console UART.
    ///
    /// `None` when no arm-virt board is installed.
    pub fn uart_rx_count(&self) -> Option<u64> {
        let uart_idx = {
            let machine = self.session.aarch64().and_then(Aarch64Core::machine)?;
            machine.devs.uart_idx
        };
        self.with_system_memory(|sys| sys.device_as::<Pl011>(uart_idx).map(|u| u.rx_count.get()))?
    }

    /// Start the recurring PL011 receive poll on the arm-virt board.
    ///
    /// The UART only pulls host input inside an MMIO read, so without this a
    /// guest that waits on the receive interrupt deadlocks: no read means no
    /// FIFO fill, no fill means no interrupt, and no interrupt means nothing
    /// prompts a read. Fiasco does exactly that — it does not poll the
    /// platform UART during normal operation — so L4Linux console input
    /// depends on this event.
    ///
    /// The poll fires on a fixed simulated-tick period, so *when* it runs is
    /// deterministic; only the host bytes it finds are not, which is inherent
    /// to interactive console input.
    pub fn register_arm_virt_uart_rx_poll(&mut self) -> Option<()> {
        let uart_idx = {
            let machine = self.session.aarch64().and_then(Aarch64Core::machine)?;
            machine.devs.uart_idx
        };
        // Only arm the poll for a backend that can deliver input on its own.
        // A queued event is never empty, which would disable the engine's
        // idealized fast-run path for every headless run that cannot receive
        // console input anyway.
        let needs_poll = self
            .with_system_memory(|sys| {
                sys.device_as::<Pl011>(uart_idx)
                    .map(Pl011::needs_rx_poll)
                    .unwrap_or(false)
            })
            .unwrap_or(false);
        if !needs_poll {
            return None;
        }
        let class_id = self.allocate_event_class_id();
        self.register_event_handler(class_id, move |engine, _owner_id, _data| {
            engine.with_system_memory_mut(|sys| {
                sys.with_device_mut::<Pl011, _>(uart_idx, Pl011::poll_backend)
            });
            engine.post_event_after(UART_RX_POLL_INTERVAL, class_id, 0, ());
        });
        self.post_event_after(UART_RX_POLL_INTERVAL, class_id, 0, ());
        Some(())
    }

    pub fn register_arm_virt_tickable_devices(&mut self) -> Option<ArmVirtTickableDevices> {
        let rtc_idx = {
            let machine = self.session.aarch64().and_then(Aarch64Core::machine)?;
            if !machine.has_quirk(QuirkKey::Platform(PlatformQuirk::ArmVirtPl031Rtc)) {
                return None;
            }
            machine.devs.rtc_idx?
        };
        let rtc_class_id = self.register_system_tickable_device_handler::<Pl031>();
        Some(ArmVirtTickableDevices {
            rtc: TickableDeviceHandle {
                class_id: rtc_class_id,
                device_idx: rtc_idx,
            },
        })
    }

    pub fn post_tickable_device_after(
        &mut self,
        delay: Tick,
        class_id: u32,
        device_idx: usize,
        cycles: u64,
    ) -> EventId {
        self.post_event_after(
            delay,
            class_id,
            0,
            TickableDeviceEvent { device_idx, cycles },
        )
    }

    /// Whether [`Self::drain_ready_events`] would run something now.
    #[cfg(feature = "jit")]
    pub(crate) fn ready_events_due(&self) -> bool {
        !self.events.is_empty()
            && self
                .events
                .peek_next_tick()
                .is_some_and(|next_tick| next_tick <= self.timing.current_cycles())
    }

    /// Run every event due by now. Returns whether any callback or handler
    /// ran: those get the whole engine and may change anything, which the
    /// FS JIT dispatcher must know (#10).
    pub(crate) fn drain_ready_events(&mut self) -> bool {
        let target_tick = self.timing.current_cycles();
        if self.events.is_empty() {
            self.events.advance_to(target_tick);
            return false;
        }
        if self
            .events
            .peek_next_tick()
            .is_some_and(|next_tick| next_tick > target_tick)
        {
            self.events.advance_to(target_tick);
            return false;
        }

        let mut queue = std::mem::take(&mut self.events);
        let mut callbacks: Vec<Box<dyn FnOnce(&mut HelmEngine<T>) + Send>> = Vec::new();
        let mut pending_events: Vec<(u32, u64, EventData)> = Vec::new();

        queue.drain_until(target_tick, |class_id, owner_id, data| {
            if class_id == ENGINE_EVENT_CALLBACK_CLASS {
                if let EventData::Boxed(boxed) = data {
                    let event = *boxed
                        .downcast::<EngineCallbackEvent<T>>()
                        .expect("engine callback event payload must match timing specialization");
                    callbacks.push(event.callback);
                }
            } else {
                pending_events.push((class_id, owner_id, data));
            }
        });

        self.events = queue;
        let ran = !callbacks.is_empty() || !pending_events.is_empty();
        if ran {
            self.events_drained += 1;
        }
        for callback in callbacks {
            callback(self);
        }
        for (class_id, owner_id, data) in pending_events {
            if let Some(mut handler) = self.event_handlers.remove(&class_id) {
                handler(self, owner_id, data);
                self.event_handlers.insert(class_id, handler);
            } else {
                log::warn!(
                    "dropping undeliverable engine event class_id={class_id} owner_id={owner_id}"
                );
            }
        }
        ran
    }

    #[inline(always)]
    pub(crate) fn advance_timing_boundary(&mut self) {
        self.timing.on_boundary(&mut self.events);
        let _ = self.drain_ready_events();
    }

    #[inline(always)]
    pub(crate) fn sync_events_to_timing(&mut self) {
        self.events.advance_to(self.timing.current_cycles());
    }
}
