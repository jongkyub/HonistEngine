//! Checks `transition` against the tables of `docs/data-model.md` itself, so
//! the code and the doc cannot drift apart.

use honist_order::{ChainFact, ExpiryReason, OrderMessage, OrderStatus, transition};

const DOC: &str = include_str!("../../../docs/data-model.md");

const STATUSES: [OrderStatus; 4] = [
    OrderStatus::Waiting,
    OrderStatus::Unsafe,
    OrderStatus::Finalized,
    OrderStatus::Expired,
];

// No catch-all arm, so a new `OrderStatus` variant stops this file compiling
// until it joins `STATUSES`.
const _: () = match STATUSES[0] {
    OrderStatus::Waiting | OrderStatus::Unsafe | OrderStatus::Finalized | OrderStatus::Expired => {}
};

const FACTS: [ChainFact; 7] = [
    ChainFact::MatchingPayment,
    ChainFact::PaymentDropped,
    ChainFact::DeadlinePassedAtSafe,
    ChainFact::OrderIdUsed,
    ChainFact::PaymentFinalized,
    ChainFact::SecondMatchingPayment,
    ChainFact::HeldPayment,
];

// No catch-all arm, so a new `ChainFact` variant stops this file compiling
// until it joins `FACTS`.
const _: () = match FACTS[0] {
    ChainFact::MatchingPayment
    | ChainFact::PaymentDropped
    | ChainFact::DeadlinePassedAtSafe
    | ChainFact::OrderIdUsed
    | ChainFact::PaymentFinalized
    | ChainFact::SecondMatchingPayment
    | ChainFact::HeldPayment => (),
};

/// The cells of the first table after `heading`, header row included,
/// separator row left out.
fn table_after(heading: &str) -> Vec<Vec<&'static str>> {
    let mut lines = DOC.lines().skip_while(|line| *line != heading);
    assert!(lines.next().is_some(), "heading {heading:?} not found");
    lines
        .skip_while(|line| !line.starts_with('|'))
        .take_while(|line| line.starts_with('|'))
        .filter(|line| !line.starts_with("|---"))
        .map(|line| line.trim_matches('|').split('|').map(str::trim).collect())
        .collect()
}

fn status(text: &str) -> OrderStatus {
    match text {
        "waiting" => OrderStatus::Waiting,
        "unsafe" => OrderStatus::Unsafe,
        "finalized" => OrderStatus::Finalized,
        "expired" => OrderStatus::Expired,
        other => panic!("unknown status {other:?}"),
    }
}

fn fact(letter: &str) -> ChainFact {
    match letter {
        "a" => ChainFact::MatchingPayment,
        "b" => ChainFact::PaymentDropped,
        "c" => ChainFact::DeadlinePassedAtSafe,
        "d" => ChainFact::OrderIdUsed,
        "e" => ChainFact::PaymentFinalized,
        "f" => ChainFact::SecondMatchingPayment,
        "g" => ChainFact::HeldPayment,
        other => panic!("unknown fact letter {other:?}"),
    }
}

/// Every cell of the "Order status grid" table as (status, fact, cell text).
fn doc_grid() -> Vec<(OrderStatus, ChainFact, &'static str)> {
    let table = table_after("### Order status grid");
    let (header, rows) = table.split_first().expect("grid table is empty");
    assert_eq!(header.first(), Some(&"Status"), "grid header {header:?}");
    let facts: Vec<ChainFact> = header[1..].iter().map(|letter| fact(letter)).collect();
    rows.iter()
        .flat_map(|row| {
            assert_eq!(row.len(), header.len(), "grid row {row:?}");
            let status = status(row[0]);
            facts
                .iter()
                .zip(&row[1..])
                .map(move |(&fact, &cell)| (status, fact, cell))
        })
        .collect()
}

/// Everything a caller of `transition` can observe about one cell.
#[derive(Debug, PartialEq, Eq)]
enum Effect {
    Legal {
        new_status: Option<OrderStatus>,
        message: Option<OrderMessage>,
        alerts_operator: bool,
    },
    Illegal {
        stops_chain_reading: bool,
    },
}

/// The effect a grid cell's text demands. The text is the new status, "no
/// change", or "illegal", then parts separated by ", ". A part the grid does
/// not define, a repeated part, or a part that does not fit the head fails.
fn expected(cell: &str) -> Effect {
    let mut parts = cell.split(", ");
    let head = parts.next().expect("split yields at least one part");
    let (mut reason, mut sent, mut alert, mut stops) = (None, None, false, false);
    for part in parts {
        let fresh = match part {
            "reason deadline" => reason.replace(ExpiryReason::Deadline).is_none(),
            "reason order id used" => reason.replace(ExpiryReason::OrderIdUsed).is_none(),
            "`duplicate_payment`" => sent.replace(OrderMessage::DuplicatePayment).is_none(),
            "`payment_held`" => sent.replace(OrderMessage::PaymentHeld).is_none(),
            "alert" => !std::mem::replace(&mut alert, true),
            "and the engine stops reading that chain" => !std::mem::replace(&mut stops, true),
            other => panic!("unknown part {other:?} in grid cell {cell:?}"),
        };
        assert!(fresh, "grid cell {cell:?} repeats the part {part:?}");
    }
    let effect = match head {
        "illegal" => Effect::Illegal {
            stops_chain_reading: std::mem::take(&mut stops),
        },
        "no change" => Effect::Legal {
            new_status: None,
            message: sent.take(),
            alerts_operator: std::mem::take(&mut alert),
        },
        to => {
            let to = status(to);
            let message = match to {
                OrderStatus::Unsafe => OrderMessage::Unsafe,
                OrderStatus::Waiting => OrderMessage::Reversed,
                OrderStatus::Finalized => OrderMessage::Finalized,
                OrderStatus::Expired => OrderMessage::Expired(
                    reason
                        .take()
                        .unwrap_or_else(|| panic!("grid cell {cell:?} gives no expiry reason")),
                ),
            };
            Effect::Legal {
                new_status: Some(to),
                message: Some(message),
                alerts_operator: std::mem::take(&mut alert),
            }
        }
    };
    assert!(
        reason.is_none() && sent.is_none() && !alert && !stops,
        "grid cell {cell:?} has a part that does not fit {head:?}"
    );
    effect
}

/// The effect `transition` gives, read through the public API only.
fn observed(status: OrderStatus, fact: ChainFact) -> Effect {
    match transition(status, fact) {
        Ok(outcome) => Effect::Legal {
            new_status: outcome.new_status(),
            message: outcome.message(),
            alerts_operator: outcome.alerts_operator(),
        },
        Err(illegal) => {
            assert_eq!((illegal.status(), illegal.fact()), (status, fact));
            Effect::Illegal {
                stops_chain_reading: illegal.stops_chain_reading(),
            }
        }
    }
}

#[test]
fn every_grid_cell_matches_transition() {
    let grid = doc_grid();
    for status in STATUSES {
        for fact in FACTS {
            let cells = grid
                .iter()
                .filter(|(s, f, _)| (*s, *f) == (status, fact))
                .count();
            assert_eq!(
                cells, 1,
                "the doc grid has {cells} cells for ({status:?}, {fact:?})"
            );
        }
    }

    let mismatches: Vec<String> = grid
        .iter()
        .filter_map(|&(status, fact, cell)| {
            let want = expected(cell);
            let got = observed(status, fact);
            (want != got).then(|| {
                format!(
                    "({status:?}, {fact:?}): doc says {cell:?}, so {want:?}; code gives {got:?}"
                )
            })
        })
        .collect();
    assert!(
        mismatches.is_empty(),
        "grid cells differ:\n{}",
        mismatches.join("\n")
    );
}

fn message(text: &str) -> (OrderMessage, bool) {
    match text {
        "`unsafe`" => (OrderMessage::Unsafe, false),
        "`finalized`" => (OrderMessage::Finalized, false),
        "`reversed`" => (OrderMessage::Reversed, false),
        "`expired`, reason deadline" => (OrderMessage::Expired(ExpiryReason::Deadline), false),
        "`expired`, reason order id used, plus an operator alert" => {
            (OrderMessage::Expired(ExpiryReason::OrderIdUsed), true)
        }
        other => panic!("unknown message text {other:?}"),
    }
}

/// Each From/To row of the "Order status" table is the move of exactly one
/// grid cell, and that cell's outcome sends the row's message and alert.
#[test]
fn every_status_table_move_sends_its_message() {
    let table = table_after("## Order status");
    let (header, rows) = table.split_first().expect("status table is empty");
    assert_eq!(header, &["From", "To", "When", "Message"]);

    let mut unclaimed: Vec<(OrderStatus, ChainFact)> = doc_grid()
        .into_iter()
        .filter(|(_, _, cell)| {
            matches!(
                expected(cell),
                Effect::Legal {
                    new_status: Some(_),
                    ..
                }
            )
        })
        .map(|(status, fact, _)| (status, fact))
        .collect();
    for row in rows {
        let (from, to) = (status(row[0]), status(row[1]));
        let (want_message, want_alert) = message(row[3]);
        let want = Effect::Legal {
            new_status: Some(to),
            message: Some(want_message),
            alerts_operator: want_alert,
        };
        let claimed = unclaimed
            .iter()
            .position(|&(status, fact)| status == from && observed(status, fact) == want);
        let Some(index) = claimed else {
            panic!("no grid cell moves {from:?} with {want:?}: {row:?}");
        };
        unclaimed.remove(index);
    }
    assert!(
        unclaimed.is_empty(),
        "grid moves missing from the status table: {unclaimed:?}"
    );
}
