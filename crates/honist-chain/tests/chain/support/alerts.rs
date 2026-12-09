//! Catches the alerts a reader raises: every `tracing` event at error level with an `alert`
//! field, on the test's own thread.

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
pub struct Alerts(Arc<Mutex<Vec<Raised>>>);

impl Alerts {
    /// Catches the alerts of this thread until the guard drops. A `#[tokio::test]` runs every
    /// task of its runtime on its own thread.
    pub fn catch() -> (Self, DefaultGuard) {
        let alerts = Self::default();
        let subscriber = tracing_subscriber::registry().with(alerts.clone());
        (alerts, tracing::subscriber::set_default(subscriber))
    }

    /// The alerts raised since the last call.
    pub fn take(&self) -> Vec<Raised> {
        std::mem::take(&mut *self.0.lock().expect("alerts"))
    }
}

impl<S: Subscriber> Layer<S> for Alerts {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        let mut fields = Fields::default();
        event.record(&mut fields);
        let Some(name) = fields.0.remove("alert") else {
            return;
        };
        assert_eq!(*event.metadata().level(), Level::ERROR, "alert {name}");
        fields.0.remove("message");
        self.0.lock().expect("alerts").push(Raised {
            name,
            fields: fields.0,
        });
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
