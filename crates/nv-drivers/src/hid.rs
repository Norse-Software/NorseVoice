//! [`HidDriver`]: a [`Driver`] built from a HID transport and a codec, running as a RustGuard
//! feature `driver.<model>` with a breaker (D4).
//!
//! The single send path: a codec's [`Request`] becomes a [`CheckedReport`] (the block list in
//! [`forbidden`](crate::forbidden)) before the feature is even asked, and transports take nothing
//! but checked reports. Repeated I/O errors (a failed write or read, no answer in time) trip the
//! breaker: the feature goes off, every later call is refused without touching the transport, and
//! the service lists the device as "detected, not controllable" with the feature's reason.
//! Errors that are not I/O (no encoding yet, a blocked report, a report the device does not
//! declare, the device saying no) are returned without counting.
//!
//! One question at a time: an exchange takes `&mut self`, so a driver never has two questions out.
//! Before each question the input queue is emptied, and after a question that timed out the next
//! one waits until the device has been quiet for [`LATE_REPLY_GRACE`] reply timeouts. So a late
//! answer is never read as the answer to the next question, even when answers do not say which
//! setting they are about.

use crate::codec::{Codec, Decoded, Request};
use crate::transport::{CheckedReport, HidTransport, TransportError};
use crate::{Driver, DriverError};
use norse_rustguard::{Breaker, Failed, Feature, Guard, ReEnable};
use nv_core::{DeviceModel, ParamSpec, Value};
use std::time::{Duration, Instant};

/// How long the device may take to answer one report.
pub const REPLY_TIMEOUT: Duration = Duration::from_millis(250);

/// After a question went unanswered, the next question first waits until the device has been
/// quiet for this many reply timeouts, discarding whatever arrives: a late answer to the old
/// question must never be read as the answer to the new one (H10 in our capture plan:
/// an answer may not say which setting it is about).
pub const LATE_REPLY_GRACE: u32 = 4;

/// The most unasked-for reports discarded before one question. A device that sends more than this
/// without being asked is treated as failing (an I/O error).
pub const MAX_DISCARDED: usize = 32;

/// I/O failures within [`BREAKER_WINDOW`] that switch a driver off.
pub const BREAKER_TRIPS: u32 = 3;

/// See [`BREAKER_TRIPS`].
pub const BREAKER_WINDOW: Duration = Duration::from_secs(60);

/// Registers (or returns the already registered) driver feature `id` on `guard`. A tripped driver
/// stays off until [`Feature::reset`] (the service resets it when the device is plugged in again).
pub fn register_feature(guard: &Guard, id: &'static str, explain: &'static str) -> Feature {
    guard
        .feature(id, explain)
        .breaker(
            Breaker::off_for_session()
                .trips_after(BREAKER_TRIPS, BREAKER_WINDOW)
                .reenable(ReEnable::Manual),
        )
        .register()
}

/// A driver for a HID device: transport `T`, wire format `C`.
pub struct HidDriver<T: HidTransport, C: Codec> {
    model: &'static DeviceModel,
    firmware: Option<String>,
    transport: T,
    codec: C,
    feature: Feature,
    reply_timeout: Duration,
    /// A question timed out, so its answer may still arrive (see [`LATE_REPLY_GRACE`]).
    late_reply_possible: bool,
}

impl<T: HidTransport, C: Codec> HidDriver<T, C> {
    /// A driver for one device. `feature` is the model's driver feature from [`register_feature`].
    pub fn new(
        model: &'static DeviceModel,
        firmware: Option<String>,
        transport: T,
        codec: C,
        feature: Feature,
    ) -> Self {
        HidDriver {
            model,
            firmware,
            transport,
            codec,
            feature,
            reply_timeout: REPLY_TIMEOUT,
            late_reply_possible: false,
        }
    }

    /// The transport (tests look at what a replay has left).
    pub fn transport(&self) -> &T {
        &self.transport
    }

    /// The same driver with a shorter reply timeout, for tests with a made-up device.
    #[cfg(test)]
    pub(crate) fn with_reply_timeout(mut self, timeout: Duration) -> Self {
        self.reply_timeout = timeout;
        self
    }

    /// Sends one request and, when it expects one, waits for the answer about `param`.
    fn exchange(&mut self, param: &ParamSpec, request: Request) -> Result<Decoded, DriverError> {
        // The one place a report is made: through the block list, before anything else.
        let report = CheckedReport::new(request.report).map_err(|b| DriverError(b.to_string()))?;
        // Then the model's own allow list: only shapes our captures have shown.
        crate::forbidden::check_allowed(self.codec.allowed(), report.as_bytes())
            .map_err(|b| DriverError(b.to_string()))?;
        if !self.feature.is_enabled() {
            return Err(self.switched_off());
        }
        let transport = &mut self.transport;
        let codec = &self.codec;
        let timeout = self.reply_timeout;
        let await_reply = request.await_reply;
        let late = &mut self.late_reply_possible;
        // Outer error: I/O, counted against the breaker. Inner error: not I/O, not counted.
        let result = self
            .feature
            .try_run(|| -> Result<Result<Decoded, String>, TransportError> {
                // One question at a time (`&mut self`), and nothing that arrived before it may
                // be read as its answer: empty the queue first. After an unanswered question,
                // wait for the device to fall quiet so its late answer is discarded too.
                let quiet = if *late {
                    timeout * LATE_REPLY_GRACE
                } else {
                    Duration::ZERO
                };
                // Refusals (a report the device does not declare, a node that is not the
                // device) come before anything is read from or sent to it, and are not I/O.
                match transport
                    .check(&report)
                    .and_then(|()| discard_pending(transport, quiet))
                {
                    Err(TransportError::Refused(e)) => return Ok(Err(e)),
                    other => other?,
                }
                *late = false;
                match transport.send_output(&report) {
                    Err(TransportError::Refused(e)) => return Ok(Err(e)),
                    other => other?,
                }
                if !await_reply {
                    return Ok(Ok(Decoded::Ack));
                }
                let deadline = Instant::now() + timeout;
                loop {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        *late = true;
                        return Err(TransportError::Timeout);
                    }
                    let input = match transport.read_input(left) {
                        Err(TransportError::Timeout) => {
                            *late = true;
                            return Err(TransportError::Timeout);
                        }
                        other => other?,
                    };
                    match codec.decode(param, &input) {
                        Ok(Decoded::NotMine) => continue,
                        Ok(d) => return Ok(Ok(d)),
                        Err(e) => return Ok(Err(e.to_string())),
                    }
                }
            });
        match result {
            Ok(Ok(d)) => Ok(d),
            Ok(Err(e)) => Err(DriverError(e)),
            Err(Failed::Error(e)) => Err(DriverError(e.to_string())),
            Err(Failed::Refused(_) | Failed::Panicked(_)) => Err(self.switched_off()),
        }
    }

    fn switched_off(&self) -> DriverError {
        DriverError(match self.feature.reason() {
            Some(r) => format!("the {} driver is switched off: {r}", self.model.name),
            None => format!("the {} driver is switched off", self.model.name),
        })
    }
}

/// Reads and drops every report already waiting, then keeps doing so until the device has said
/// nothing for `quiet` (zero: only what is already queued). At most [`MAX_DISCARDED`] reports.
fn discard_pending<T: HidTransport>(
    transport: &mut T,
    quiet: Duration,
) -> Result<(), TransportError> {
    for _ in 0..MAX_DISCARDED {
        match transport.read_input(quiet) {
            Ok(_) => continue,
            Err(TransportError::Timeout) => return Ok(()),
            Err(e) => return Err(e),
        }
    }
    Err(TransportError::Io(format!(
        "the device sent more than {MAX_DISCARDED} reports nobody asked for"
    )))
}

impl<T: HidTransport, C: Codec> Driver for HidDriver<T, C> {
    fn model(&self) -> &'static DeviceModel {
        self.model
    }

    fn firmware(&self) -> Option<String> {
        self.firmware.clone()
    }

    fn is_simulated(&self) -> bool {
        false
    }

    fn read(&mut self, param: &ParamSpec) -> Result<Value, DriverError> {
        let request = self
            .codec
            .encode_query(param)
            .map_err(|e| DriverError(e.to_string()))?;
        match self.exchange(param, request)? {
            Decoded::Value(v) => Ok(v),
            Decoded::Refused(why) | Decoded::Unknown(why) => Err(DriverError(why)),
            Decoded::Ack | Decoded::NotMine => Err(DriverError(format!(
                "the device answered without a value for {}",
                param.id
            ))),
        }
    }

    fn watched(&self) -> &'static [&'static str] {
        self.codec.watched()
    }

    fn write_path(&self, param: &ParamSpec) -> Result<(), DriverError> {
        self.codec
            .write_path(param)
            .map_err(|e| DriverError(e.to_string()))
    }

    fn quantize(&self, param: &ParamSpec, value: Value) -> Value {
        self.codec.quantize(param, value)
    }

    fn write(&mut self, param: &ParamSpec, value: Value) -> Result<(), DriverError> {
        let request = self
            .codec
            .encode_set(param, value)
            .map_err(|e| DriverError(e.to_string()))?;
        match self.exchange(param, request)? {
            Decoded::Value(_) | Decoded::Ack => {
                // Give the device time before the read-back that always follows a write.
                let settle = self.codec.settle(param);
                if !settle.is_zero() {
                    std::thread::sleep(settle);
                }
                Ok(())
            }
            Decoded::Refused(why) | Decoded::Unknown(why) => Err(DriverError(why)),
            Decoded::NotMine => Err(DriverError("the device did not confirm".into())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::CodecError;
    use crate::forbidden::{AllowedReport, AllowedValue};
    use crate::models::PODMIC_USB;
    use crate::replay::tests::synthetic;
    use norse_rustguard::GuardBuilder;
    use norse_rustguard::testkit::FakeSystem;
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    /// A made-up codec for tests (not any device's protocol): query = `[0x10, 0xaa, 0x01]`, answer
    /// `[0x11, 0xaa, value]`. Writes of `input.mute` encode as the service report, which must never
    /// get through.
    struct TestCodec;

    impl Codec for TestCodec {
        fn encode_query(&self, _: &ParamSpec) -> Result<Request, CodecError> {
            Ok(Request {
                report: vec![0x10, 0xaa, 0x01],
                await_reply: true,
            })
        }
        fn encode_set(&self, p: &ParamSpec, _: Value) -> Result<Request, CodecError> {
            let id = if p.id == "input.mute" { 0x02 } else { 0x10 };
            Ok(Request {
                report: vec![id, 0xbb],
                await_reply: false,
            })
        }
        fn decode(&self, _: &ParamSpec, r: &[u8]) -> Result<Decoded, CodecError> {
            match r {
                [0x11, 0xaa, v] => Ok(Decoded::Value(Value::Number(f32::from(*v)))),
                [0x11, ..] => Err(CodecError::Malformed(format!("{r:02x?}"))),
                _ => Ok(Decoded::NotMine),
            }
        }
        fn allowed(&self) -> &'static [AllowedReport] {
            // The service report (0x02) is on the list on purpose: the block list must stop it
            // even when a codec's own list would let it through.
            &[
                AllowedReport {
                    prefix: &[0x10, 0xaa, 0x01],
                    value: AllowedValue::None,
                    len: 3,
                },
                AllowedReport {
                    prefix: &[0x10],
                    value: AllowedValue::Byte(&[0xbb]),
                    len: 2,
                },
                AllowedReport {
                    prefix: &[0x02],
                    value: AllowedValue::Byte(&[0xbb]),
                    len: 2,
                },
            ]
        }
    }

    /// Sends one report the allow list does not have.
    struct Unlisted;

    impl Codec for Unlisted {
        fn encode_query(&self, _: &ParamSpec) -> Result<Request, CodecError> {
            Ok(Request {
                report: vec![0x10, 0xaa, 0x02],
                await_reply: false,
            })
        }
        fn encode_set(&self, _: &ParamSpec, _: Value) -> Result<Request, CodecError> {
            self.encode_query(param("hpf.enabled"))
        }
        fn decode(&self, _: &ParamSpec, _: &[u8]) -> Result<Decoded, CodecError> {
            Ok(Decoded::Ack)
        }
        fn allowed(&self) -> &'static [AllowedReport] {
            TestCodec.allowed()
        }
    }

    #[test]
    fn a_report_off_the_allow_list_never_reaches_the_transport() {
        let fake = FakeSystem::new();
        let (_g, f) = feature(&fake);
        let rec = Recorder::default();
        let mut d = HidDriver::new(&PODMIC_USB, None, rec.clone(), Unlisted, f.clone());
        let err = d
            .write(param("hpf.enabled"), Value::Bool(true))
            .unwrap_err();
        assert!(err.0.contains("never sent"), "{err}");
        assert!(rec.sent.lock().unwrap().is_empty());
        assert!(f.is_enabled());
    }

    /// Records every report that reaches it; fails every call when `fail` is set.
    #[derive(Clone, Default)]
    struct Recorder {
        sent: Arc<Mutex<Vec<Vec<u8>>>>,
        fail: bool,
    }

    impl HidTransport for Recorder {
        fn send_output(&mut self, r: &CheckedReport) -> Result<(), TransportError> {
            if self.fail {
                return Err(TransportError::Io("unplugged".into()));
            }
            self.sent.lock().unwrap().push(r.as_bytes().to_vec());
            Ok(())
        }
        fn read_input(&mut self, _: Duration) -> Result<Vec<u8>, TransportError> {
            Err(TransportError::Timeout)
        }
    }

    fn feature(fake: &FakeSystem) -> (Guard, Feature) {
        let guard = GuardBuilder::new("nv-drivers-hid-test")
            .testkit(fake)
            .start_detached();
        let f = register_feature(&guard, "driver.test", "Talks to a test device");
        (guard, f)
    }

    fn param(id: &str) -> &'static ParamSpec {
        PODMIC_USB.param(id).unwrap()
    }

    #[test]
    fn a_codec_test_is_just_a_fixture() {
        let fake = FakeSystem::new();
        let (_g, f) = feature(&fake);
        let mut d = HidDriver::new(&PODMIC_USB, None, synthetic(), TestCodec, f);
        assert_eq!(d.read(param("monitor.mix")).unwrap(), Value::Number(42.0));
        assert!(d.transport().finished());
    }

    #[test]
    fn a_blocked_report_never_reaches_the_transport() {
        let fake = FakeSystem::new();
        let (_g, f) = feature(&fake);
        let rec = Recorder::default();
        let mut d = HidDriver::new(&PODMIC_USB, None, rec.clone(), TestCodec, f.clone());
        let err = d.write(param("input.mute"), Value::Bool(true)).unwrap_err();
        assert!(err.0.contains("never sent"), "{err}");
        d.write(param("hpf.enabled"), Value::Bool(true)).unwrap();
        assert_eq!(*rec.sent.lock().unwrap(), [vec![0x10, 0xbb]]);
        // A blocked report is a codec bug, not an I/O error: the driver stays on.
        assert!(f.is_enabled());
    }

    #[test]
    fn repeated_io_errors_switch_the_driver_off() {
        let fake = FakeSystem::new();
        let (_g, f) = feature(&fake);
        let rec = Recorder {
            fail: true,
            ..Recorder::default()
        };
        let mut d = HidDriver::new(&PODMIC_USB, None, rec, TestCodec, f.clone());
        for _ in 0..BREAKER_TRIPS {
            assert!(d.write(param("hpf.enabled"), Value::Bool(true)).is_err());
        }
        assert!(!f.is_enabled());
        let err = d.read(param("hpf.enabled")).unwrap_err();
        assert!(err.0.contains("switched off"), "{err}");
        // Plugging in again resets it.
        f.reset();
        assert!(f.is_enabled());
    }

    /// A made-up device that answers every query in order, each answer `delay` after its query
    /// (never before the answer to an earlier one), carrying 1, 2, 3 ... in turn: the answer
    /// says nothing about which question it belongs to (H10). Real time, no polling: a read
    /// sleeps until the next answer arrives or the timeout ends.
    #[derive(Clone)]
    struct SlowDevice {
        delays: Arc<Mutex<VecDeque<Duration>>>,
        queue: Arc<Mutex<VecDeque<(Instant, u8)>>>,
        asked: Arc<Mutex<u8>>,
    }

    impl SlowDevice {
        fn new(delays: &[Duration]) -> Self {
            SlowDevice {
                delays: Arc::new(Mutex::new(delays.iter().copied().collect())),
                queue: Arc::default(),
                asked: Arc::default(),
            }
        }

        /// An answer that arrives with nobody asking.
        fn unasked(&self, value: u8) {
            self.queue
                .lock()
                .unwrap()
                .push_back((Instant::now(), value));
        }
    }

    impl HidTransport for SlowDevice {
        fn send_output(&mut self, r: &CheckedReport) -> Result<(), TransportError> {
            if r.as_bytes() != [0x10, 0xaa, 0x01] {
                return Ok(());
            }
            let mut asked = self.asked.lock().unwrap();
            *asked += 1;
            let delay = self.delays.lock().unwrap().pop_front().unwrap_or_default();
            let mut q = self.queue.lock().unwrap();
            let after = q.back().map_or(Instant::now(), |(t, _)| *t);
            q.push_back(((Instant::now() + delay).max(after), *asked));
            Ok(())
        }

        fn read_input(&mut self, timeout: Duration) -> Result<Vec<u8>, TransportError> {
            let end = Instant::now() + timeout;
            let next = self.queue.lock().unwrap().front().copied();
            match next {
                Some((at, v)) if at <= end => {
                    std::thread::sleep(at.saturating_duration_since(Instant::now()));
                    self.queue.lock().unwrap().pop_front();
                    Ok(vec![0x11, 0xaa, v])
                }
                _ => {
                    std::thread::sleep(timeout);
                    Err(TransportError::Timeout)
                }
            }
        }
    }

    #[test]
    fn a_late_answer_is_never_read_as_the_next_one() {
        let fake = FakeSystem::new();
        let (_g, f) = feature(&fake);
        let ms = Duration::from_millis;
        // The first answer comes 60 ms after its question, well after the 20 ms timeout but
        // while the second question is waiting. The second answer is quick.
        let dev = SlowDevice::new(&[ms(60), ms(1)]);
        let mut d = HidDriver::new(&PODMIC_USB, None, dev.clone(), TestCodec, f.clone());
        d.reply_timeout = ms(20);
        let err = d.read(param("comp.ratio")).unwrap_err();
        assert!(err.0.contains("in time"), "{err}");
        assert!(d.late_reply_possible);
        // Without the quiet wait this would be 1: the first question's answer.
        assert_eq!(d.read(param("comp.attack")).unwrap(), Value::Number(2.0));
        assert!(!d.late_reply_possible);
        assert!(dev.queue.lock().unwrap().is_empty());
        // A timeout is an I/O error, but one is not enough to switch the driver off.
        assert!(f.is_enabled());
    }

    #[test]
    fn reports_nobody_asked_for_are_dropped_before_a_question() {
        let fake = FakeSystem::new();
        let (_g, f) = feature(&fake);
        let dev = SlowDevice::new(&[]);
        let mut d = HidDriver::new(&PODMIC_USB, None, dev.clone(), TestCodec, f.clone());
        d.reply_timeout = Duration::from_millis(50);
        dev.unasked(77);
        dev.unasked(78);
        // The two stale reports are dropped; the answer to the first question carries 1.
        assert_eq!(d.read(param("gate.range")).unwrap(), Value::Number(1.0));

        // A device that never stops talking is treated as failing, and nothing is sent to it.
        for v in 0..=MAX_DISCARDED as u8 {
            dev.unasked(v);
        }
        let err = d.read(param("gate.range")).unwrap_err();
        assert!(err.0.contains("nobody asked for"), "{err}");
        assert_eq!(*dev.asked.lock().unwrap(), 1);
    }

    #[test]
    fn a_device_that_does_not_answer_times_out() {
        let fake = FakeSystem::new();
        let (_g, f) = feature(&fake);
        let mut d = HidDriver::new(&PODMIC_USB, None, Recorder::default(), TestCodec, f);
        d.reply_timeout = Duration::from_millis(5);
        let err = d.read(param("hpf.enabled")).unwrap_err();
        assert!(err.0.contains("in time"), "{err}");
    }
}
