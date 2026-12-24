// RTICv2 Monotonic impl
use super::{FTimer, General};
use crate::{pac, rcc::Rcc};
use atomic_polyfill::{AtomicU64, Ordering};
use core::marker::PhantomData;
use fugit::InstantOrd;
use rtic_time::timer_queue::TimerQueueBackend;
use rtic_time::{
    half_period_counter::calculate_now, monotonic::TimerQueueBasedMonotonic,
    timer_queue::TimerQueue, Monotonic, Timebase,
};

pub struct MonoTimer<TIM, const FREQ: u64> {
    _tim: PhantomData<TIM>,
}
/// `MonoTimer` with precision of 1 μs (1 MHz sampling)
pub type MonoTimerUs<TIM> = MonoTimer<TIM, 1_000_000>;

pub struct MonoTimerBackend<TIM> {
    _tim: PhantomData<TIM>,
}

impl<TIM: 'static, const FREQ: u64> TimerQueueBasedMonotonic for MonoTimer<TIM, FREQ>
where
    MonoTimerBackend<TIM>: TimerQueueBackend<Ticks = u64>,
{
    type Backend = MonoTimerBackend<TIM>;
    type Instant = fugit::MonotonicTimerInstantU64<FREQ>;
    type Duration = fugit::TimerDurationU64<FREQ>;
}

pub trait MonoTimerExt: Sized {
    fn monotonic<const FREQ: u64>(
        self,
        nvic: &mut cortex_m::peripheral::NVIC,
        rcc: &mut Rcc,
    ) -> MonoTimer<Self, FREQ>;
    fn monotonic_us(
        self,
        nvic: &mut cortex_m::peripheral::NVIC,
        rcc: &mut Rcc,
    ) -> MonoTimer<Self, 1_000_000> {
        self.monotonic::<1_000_000>(nvic, rcc)
    }
}

impl<TIM: 'static, const FREQ: u64> embedded_hal::delay::DelayNs for MonoTimer<TIM, FREQ>
where
    Self: Monotonic
        + Timebase<
            Instant = fugit::MonotonicTimerInstantU64<FREQ>,
            Duration = fugit::TimerDurationU64<FREQ>,
        >,
{
    fn delay_ns(&mut self, ns: u32) {
        let now = Self::now();
        let mut done = now + <Self as Timebase>::Duration::from_nanos_at_least(ns.into());
        if now != done {
            // Compensate for sub-tick uncertainty
            done += <Self as Timebase>::Duration::from_ticks(1);
        }

        while !InstantOrd::is_at_least(Self::now(), done) {}
    }

    fn delay_us(&mut self, us: u32) {
        let now = Self::now();
        let mut done = now + <Self as Timebase>::Duration::from_micros_at_least(us.into());
        if now != done {
            // Compensate for sub-tick uncertainty
            done += <Self as Timebase>::Duration::from_ticks(1);
        }

        while !InstantOrd::is_at_least(Self::now(), done) {}
    }

    fn delay_ms(&mut self, ms: u32) {
        let now = Self::now();
        let mut done = now + <Self as Timebase>::Duration::from_millis_at_least(ms.into());
        if now != done {
            // Compensate for sub-tick uncertainty
            done += <Self as Timebase>::Duration::from_ticks(1);
        }

        while !InstantOrd::is_at_least(Self::now(), done) {}
    }
}

impl<TIM: 'static, const FREQ: u64> embedded_hal_async::delay::DelayNs for MonoTimer<TIM, FREQ>
where
    Self: Monotonic
        + Timebase<Instant = fugit::MonotonicTimerInstantU64<FREQ>, Duration = fugit::TimerDurationU64<FREQ>>,
{
    #[inline]
    async fn delay_ns(&mut self, ns: u32) {
        Self::delay(<Self as Timebase>::Duration::from_nanos_at_least(ns.into())).await;
    }

    #[inline]
    async fn delay_us(&mut self, us: u32) {
        Self::delay(<Self as Timebase>::Duration::from_micros_at_least(
            us.into(),
        ))
        .await;
    }

    #[inline]
    async fn delay_ms(&mut self, ms: u32) {
        Self::delay(<Self as Timebase>::Duration::from_millis_at_least(
            ms.into(),
        ))
        .await;
    }
}

const fn cortex_logical2hw(logical: u8, nvic_prio_bits: u8) -> u8 {
    ((1 << nvic_prio_bits) - logical) << (8 - nvic_prio_bits)
}

pub(crate) unsafe fn set_monotonic_prio(
    nvic: &mut cortex_m::peripheral::NVIC,
    prio_bits: u8,
    interrupt: impl cortex_m::interrupt::InterruptNumber,
) {
    extern "C" {
        static RTIC_ASYNC_MAX_LOGICAL_PRIO: u8;
    }

    let max_prio = RTIC_ASYNC_MAX_LOGICAL_PRIO.max(1).min(1 << prio_bits);

    let hw_prio = cortex_logical2hw(max_prio, prio_bits);

    nvic.set_priority(interrupt, hw_prio);
}

#[doc(hidden)]
#[macro_export]
macro_rules! __internal_create_stm32_timer_interrupt {
    ($timer:ident) => {
        #[no_mangle]
        #[allow(non_snake_case)]
        unsafe extern "C" fn $timer() {
            use monomod::TimerQueueBackend;
            use $crate::timer::monotonics as monomod;
            monomod::MonoTimerBackend::<$crate::pac::$timer>::timer_queue()
                .on_monotonic_interrupt();
        }
    };
}

trait TimerWord: TryFrom<u64> {
    const HALF_PERIOD_VALUE: Self;
    fn trunc_from_u64(val: u64) -> Self;
}

impl TimerWord for u8 {
    const HALF_PERIOD_VALUE: Self = 0x80;
    fn trunc_from_u64(val: u64) -> Self {
        val as Self
    }
}
impl TimerWord for u16 {
    const HALF_PERIOD_VALUE: u16 = 0x8000;
    fn trunc_from_u64(val: u64) -> Self {
        val as Self
    }
}
impl TimerWord for u32 {
    const HALF_PERIOD_VALUE: u32 = 0x8000_0000;
    fn trunc_from_u64(val: u64) -> Self {
        val as Self
    }
}
impl TimerWord for u64 {
    const HALF_PERIOD_VALUE: u64 = 0x8000_0000_0000_0000;
    fn trunc_from_u64(val: u64) -> Self {
        val as Self
    }
}
fn half_period_value<T: TimerWord>() -> T {
    T::HALF_PERIOD_VALUE
}
fn compute_compare_value<T: TimerWord>(
    instant: u64,
    now: u64,
) -> T {
    // Since the timer may or may not overflow based on the requested compare val, we check how many ticks are left.
    // `wrapping_sub` takes care of the u64 integer overflow special case.
    let val = if T::try_from(instant.wrapping_sub(now)).is_ok() {
        instant
    } else {
        // In the past or will overflow
        0
    };

    T::trunc_from_u64(val)
}

macro_rules! make_timer {
    ($tim: ident, $timer:ident, $overflow:ident, $tq:ident$(, doc: ($($doc:tt)*))?) => {
        static $overflow: AtomicU64 = AtomicU64::new(0);
        static $tq: TimerQueue<MonoTimerBackend<pac::$timer>> = TimerQueue::new();

        impl MonoTimerExt for pac::$timer {
            fn monotonic<const FREQ: u64>(
                self,
                nvic: &mut cortex_m::peripheral::NVIC,
                rcc: &mut Rcc,
            ) -> MonoTimer<Self, FREQ> {
                FTimer::new(self, rcc).monotonic(nvic)
            }
        }

        impl<const FREQ: u64> FTimer<pac::$timer, FREQ> {
            pub fn monotonic(
                mut self,
                nvic: &mut cortex_m::peripheral::NVIC,
            ) -> MonoTimer<pac::$timer, FREQ> {
                __internal_create_stm32_timer_interrupt!($timer);

                // Enable full-period interrupt.
                self.tim.dier().modify(|_, w| w.uie().set_bit());

                // Configure and enable half-period interrupt
                self.tim.ccr1().write(|w|
                    w.ccr().set(half_period_value::<<pac::$timer as General>::Width>())
                );
                self.tim.dier().modify(|_, w| w.cc1ie().set_bit());

                // Trigger an update event to load the prescaler value to the clock.
                self.tim.egr().write(|w| w.ug().set_bit());

                // Clear timer value so it is known that we are at the first half period
                self.tim.cnt().write(|w| unsafe { w.bits(1) });

                // Triggering the update event might have raised overflow interrupts.
                // Clear them to return to a known state.
                self.tim.sr().write(|w| {
                    w.uif().clear_bit();
                    w.cc1if().clear_bit();
                    w.cc2if().clear_bit()
                });

                $tq.initialize(MonoTimerBackend::<pac::$timer> { _tim: PhantomData });
                $overflow.store(0, Ordering::SeqCst);

                // Start the counter.
                self.tim.enable_counter(true);

                // SAFETY: We take full ownership of the peripheral and interrupt vector,
                // plus we are not using any external shared resources so we won't impact
                // basepri/source masking based critical sections.
                unsafe {
                    set_monotonic_prio(nvic, pac::NVIC_PRIO_BITS, <pac::$timer>::IRQ);
                    cortex_m::peripheral::NVIC::unmask(<pac::$timer>::IRQ);
                }
                MonoTimer { _tim: PhantomData }
            }
        }

        impl MonoTimerBackend<pac::$timer> {
            #[inline(always)]
            fn tim() -> &'static pac::$tim::RegisterBlock {
                unsafe { &*<pac::$timer>::ptr() }
            }
        }

        impl TimerQueueBackend for MonoTimerBackend<pac::$timer> {
            type Ticks = u64;

            fn now() -> Self::Ticks {
                calculate_now(
                    || $overflow.load(Ordering::Relaxed),
                    || Self::tim().cnt().read().cnt().bits(),
                )
            }

            fn set_compare(instant: Self::Ticks) {
                let now = Self::now();

                Self::tim().ccr2().write(|r| r.ccr().set(compute_compare_value(instant, now)));
            }

            fn clear_compare_flag() {
                Self::tim().sr().write(|w| w.cc2if().clear_bit());
            }

            fn pend_interrupt() {
                cortex_m::peripheral::NVIC::pend(<pac::$timer>::IRQ);
            }

            fn enable_timer() {
                Self::tim().dier().modify(|_, w| w.cc2ie().set_bit());
            }

            fn disable_timer() {
                Self::tim().dier().modify(|_, w| w.cc2ie().clear_bit());
            }

            fn on_interrupt() {
                // Full period
                if Self::tim().sr().read().uif().bit_is_set() {
                    Self::tim().sr().write(|w| w.uif().clear_bit());
                    let prev = $overflow.fetch_add(1, Ordering::Relaxed);
                    ::core::assert!(
                        !prev.is_multiple_of(2),
                        "Monotonic must have missed an interrupt!"
                    );
                }
                // Half period
                if Self::tim().sr().read().cc1if().bit_is_set() {
                    Self::tim().sr().write(|w| w.cc1if().clear_bit());
                    let prev = $overflow.fetch_add(1, Ordering::Relaxed);
                    ::core::assert!(
                        prev.is_multiple_of(2),
                        "Monotonic must have missed an interrupt!"
                    );
                }
            }

            fn timer_queue() -> &'static TimerQueue<Self> {
                &$tq
            }
        }
    };
}

cfg_select! {
    feature = "rtic-tim2" => {
        #[cfg(feature = "tim2")]
        make_timer!(tim2, TIM2, TIMER2_OVERFLOWS, TIMER2_TQ);
    }
    feature = "rtic-tim3" => {
        #[cfg(feature = "tim3")]
        make_timer!(tim3, TIM3, TIMER3_OVERFLOWS, TIMER3_TQ);
    }
    feature = "rtic-tim4" => {
        #[cfg(feature = "tim4")]
        make_timer!(tim4, TIM4, TIMER4_OVERFLOWS, TIMER4_TQ);
    }
    feature = "rtic-tim5" => {
        #[cfg(feature = "tim5")]
        make_timer!(tim5, TIM5, TIMER5_OVERFLOWS, TIMER5_TQ);
    }
}

pub trait Irq {
    const IRQ: pac::Interrupt;
}
#[cfg(feature = "tim2")]
impl Irq for pac::TIM2 {
    const IRQ: pac::Interrupt = pac::Interrupt::TIM2;
}
#[cfg(feature = "tim3")]
impl Irq for pac::TIM3 {
    const IRQ: pac::Interrupt = pac::Interrupt::TIM3;
}
#[cfg(feature = "tim4")]
impl Irq for pac::TIM4 {
    const IRQ: pac::Interrupt = pac::Interrupt::TIM4;
}
#[cfg(feature = "tim5")]
impl Irq for pac::TIM5 {
    const IRQ: pac::Interrupt = pac::Interrupt::TIM5;
}
