//! Order status model: the one pure function that decides what a chain fact
//! does to an order, following the order status grid in `docs/data-model.md`.

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum OrderStatus {
    Waiting,
    /// A matching payment record lies in a block at the OP Stack's `unsafe` level, the tag
    /// `latest`. Nothing is wrong with the payment.
    Unsafe,
    Finalized,
    Expired,
}

/// The seven chain facts a to g of the grid in `docs/data-model.md`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ChainFact {
    /// a: a matching payment record appears.
    MatchingPayment,
    /// b: the order's payment record is dropped and none other matches.
    PaymentDropped,
    /// c: the deadline has passed at the safe level and no live record
    /// carries the order's terms.
    DeadlinePassedAtSafe,
    /// d: the order id was used with other terms on the order's checkout
    /// contract, in a safe block.
    OrderIdUsed,
    /// e: the payment's block is finalized by hash.
    PaymentFinalized,
    /// f: a second matching payment record appears.
    SecondMatchingPayment,
    /// g: a live record carries the order's terms without the matching
    /// transfer.
    HeldPayment,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ExpiryReason {
    Deadline,
    OrderIdUsed,
}

/// The six order messages. Only `expired` carries a reason.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum OrderMessage {
    Unsafe,
    Finalized,
    Reversed,
    Expired(ExpiryReason),
    DuplicatePayment,
    PaymentHeld,
}

/// A status change. Each variant fixes both the new status and the one
/// message the change sends.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Move {
    /// To `unsafe`, sends `unsafe`.
    Unsafe,
    /// Back to waiting, sends `reversed`.
    Reversed,
    /// To finalized, sends `finalized`.
    Finalized,
    /// To expired, sends `expired` with this reason. Reason
    /// [`ExpiryReason::OrderIdUsed`] also alerts the operator.
    Expired(ExpiryReason),
}

/// What the engine does when a chain fact reaches an order in a status the
/// grid allows. Read it through [`Outcome::new_status`],
/// [`Outcome::message`], and [`Outcome::alerts_operator`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Outcome {
    Move(Move),
    NoChange,
    /// No change, and the operator is alerted.
    NoChangeAlert,
    /// No change, a `duplicate_payment` message, and an operator alert.
    DuplicatePayment,
    /// No change, a `payment_held` message, and an operator alert.
    PaymentHeld,
}

impl Outcome {
    pub fn new_status(self) -> Option<OrderStatus> {
        match self {
            Self::Move(Move::Unsafe) => Some(OrderStatus::Unsafe),
            Self::Move(Move::Reversed) => Some(OrderStatus::Waiting),
            Self::Move(Move::Finalized) => Some(OrderStatus::Finalized),
            Self::Move(Move::Expired(_)) => Some(OrderStatus::Expired),
            Self::NoChange | Self::NoChangeAlert | Self::DuplicatePayment | Self::PaymentHeld => {
                None
            }
        }
    }

    pub fn message(self) -> Option<OrderMessage> {
        match self {
            Self::Move(Move::Unsafe) => Some(OrderMessage::Unsafe),
            Self::Move(Move::Reversed) => Some(OrderMessage::Reversed),
            Self::Move(Move::Finalized) => Some(OrderMessage::Finalized),
            Self::Move(Move::Expired(reason)) => Some(OrderMessage::Expired(reason)),
            Self::DuplicatePayment => Some(OrderMessage::DuplicatePayment),
            Self::PaymentHeld => Some(OrderMessage::PaymentHeld),
            Self::NoChange | Self::NoChangeAlert => None,
        }
    }

    /// Whether this outcome alerts the operator. A matching payment whose
    /// block time is past the deadline also alerts, whatever the status, but
    /// block time is not an input here, so the caller raises that alert.
    pub fn alerts_operator(self) -> bool {
        match self {
            Self::Move(Move::Expired(ExpiryReason::OrderIdUsed))
            | Self::NoChangeAlert
            | Self::DuplicatePayment
            | Self::PaymentHeld => true,
            Self::Move(
                Move::Unsafe
                | Move::Reversed
                | Move::Finalized
                | Move::Expired(ExpiryReason::Deadline),
            )
            | Self::NoChange => false,
        }
    }
}

/// A pair the grid marks illegal. The engine records the event, alerts the
/// operator, and leaves the status as it is. Only [`transition`] builds one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct IllegalTransition {
    status: OrderStatus,
    fact: ChainFact,
    stops_chain_reading: bool,
}

impl IllegalTransition {
    pub fn status(self) -> OrderStatus {
        self.status
    }

    pub fn fact(self) -> ChainFact {
        self.fact
    }

    /// True when the engine must also stop reading that chain.
    pub fn stops_chain_reading(self) -> bool {
        self.stops_chain_reading
    }
}

/// The order status grid of `docs/data-model.md`, one arm per cell.
// The workspace lints `clippy::wildcard_enum_match_arm` and
// `clippy::match_wildcard_for_single_variants` reject a `_` or catch-all
// binding arm only when the matched value is an enum, not a tuple, so
// `transition` nests a `fact` match inside a `status` match instead of
// matching on `(status, fact)`.
pub fn transition(status: OrderStatus, fact: ChainFact) -> Result<Outcome, IllegalTransition> {
    let illegal = Err(IllegalTransition {
        status,
        fact,
        stops_chain_reading: false,
    });
    match status {
        OrderStatus::Waiting => match fact {
            ChainFact::MatchingPayment => Ok(Outcome::Move(Move::Unsafe)),
            ChainFact::PaymentDropped => illegal,
            ChainFact::DeadlinePassedAtSafe => {
                Ok(Outcome::Move(Move::Expired(ExpiryReason::Deadline)))
            }
            ChainFact::OrderIdUsed => Ok(Outcome::Move(Move::Expired(ExpiryReason::OrderIdUsed))),
            ChainFact::PaymentFinalized => illegal,
            ChainFact::SecondMatchingPayment => illegal,
            ChainFact::HeldPayment => Ok(Outcome::PaymentHeld),
        },
        OrderStatus::Unsafe => match fact {
            ChainFact::MatchingPayment => Ok(Outcome::NoChange),
            ChainFact::PaymentDropped => Ok(Outcome::Move(Move::Reversed)),
            ChainFact::DeadlinePassedAtSafe => Ok(Outcome::NoChange),
            ChainFact::OrderIdUsed => Ok(Outcome::NoChangeAlert),
            ChainFact::PaymentFinalized => Ok(Outcome::Move(Move::Finalized)),
            ChainFact::SecondMatchingPayment => Ok(Outcome::DuplicatePayment),
            ChainFact::HeldPayment => illegal,
        },
        OrderStatus::Finalized => match fact {
            ChainFact::MatchingPayment => Ok(Outcome::NoChange),
            ChainFact::PaymentDropped => Err(IllegalTransition {
                status,
                fact,
                stops_chain_reading: true,
            }),
            ChainFact::DeadlinePassedAtSafe => Ok(Outcome::NoChange),
            ChainFact::OrderIdUsed => Ok(Outcome::NoChangeAlert),
            ChainFact::PaymentFinalized => Ok(Outcome::NoChange),
            ChainFact::SecondMatchingPayment => Ok(Outcome::DuplicatePayment),
            ChainFact::HeldPayment => illegal,
        },
        OrderStatus::Expired => match fact {
            ChainFact::MatchingPayment => Ok(Outcome::Move(Move::Unsafe)),
            ChainFact::PaymentDropped => illegal,
            ChainFact::DeadlinePassedAtSafe => Ok(Outcome::NoChange),
            ChainFact::OrderIdUsed => Ok(Outcome::NoChangeAlert),
            ChainFact::PaymentFinalized => illegal,
            ChainFact::SecondMatchingPayment => illegal,
            ChainFact::HeldPayment => Ok(Outcome::PaymentHeld),
        },
    }
}
