//! Catches the alerts a reader raises, every `tracing` event at error level with an `alert` field,
//! and its warnings, every event at warn level with a `warning` field, on the test's own thread.

use std::collections::BTreeMap;
use std::fmt::Debug;
use std::sync::{Arc, Mutex};

use tracing::field::{Field, Visit};
use tracing::subscriber::DefaultGuard;
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::{Context, Layer, SubscriberExt};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Raised {
    pub name: String,
    pub fields: BTreeMap<String, String>,
}

impl Raised {
    pub fn field(&self, name: &str) -> &str {
        self.fields
            .get(name)
            .unwrap_or_else(|| panic!("alert {} has no field {name}: {self:?}", self.name))
    }
}

#[derive(Clone, Default)]
pub struct Alerts {
    alerts: Arc<Mutex<Vec<Raised>>>,
    warnings: Arc<Mutex<Vec<Raised>>>,
}

impl Alerts {
    /// Catches the alerts and warnings of this thread until the guard drops. A `#[tokio::test]`
    /// runs every task of its runtime on its own thread.
    pub fn catch() -> (Self, DefaultGuard) {
        let alerts = Self::default();
        let subscriber = tracing_subscriber::registry().with(alerts.clone());
        (alerts, tracing::subscriber::set_default(subscriber))
    }

    /// The alerts raised since the last call.
    pub fn take(&self) -> Vec<Raised> {
        std::mem::take(&mut *self.alerts.lock().expect("alerts"))
    }

    /// The alerts raised since the last call, without the `unreadable_checkout_log` alerts of
    /// `emitter`. A test about block facts lets a log emitter stand for a checkout contract, and
    /// each log of the emitter is no `OrderPaid` log, so it raises that alert.
    pub fn take_besides_emitter(&self, emitter: alloy_primitives::Address) -> Vec<Raised> {
        let emitter = emitter.to_string();
        self.take()
            .into_iter()
            .filter(|raised| {
                raised.name != "unreadable_checkout_log"
                    || raised.fields.get("contract") != Some(&emitter)
            })
            .collect()
    }

    /// The warnings emitted since the last call.
    pub fn take_warnings(&self) -> Vec<Raised> {
        std::mem::take(&mut *self.warnings.lock().expect("warnings"))
    }
}

impl<S: Subscriber> Layer<S> for Alerts {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        let mut fields = Fields::default();
        event.record(&mut fields);
        fields.0.remove("message");
        if let Some(name) = fields.0.remove("alert") {
            assert_eq!(*event.metadata().level(), Level::ERROR, "alert {name}");
            self.alerts.lock().expect("alerts").push(Raised {
                name,
                fields: fields.0,
            });
        } else if let Some(name) = fields.0.remove("warning") {
            assert_eq!(*event.metadata().level(), Level::WARN, "warning {name}");
            self.warnings.lock().expect("warnings").push(Raised {
                name,
                fields: fields.0,
            });
        }
    }
}

#[derive(Default)]
struct Fields(BTreeMap<String, String>);

impl Visit for Fields {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.0.insert(field.name().to_owned(), value.to_owned());
    }

    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        self.0.insert(field.name().to_owned(), format!("{value:?}"));
    }
}
