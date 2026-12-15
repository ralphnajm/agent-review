//! Where a notice for a bot goes: its main thread, which is the user's, or
//! the side thread of the ticket the notice is about. Every notice reaches a
//! bot through one place (`WorkspaceView::route_bot_notice`), which asks
//! [`route`]; the rules are here, apart from the windows, so they're tested
//! without them.

/// Where a notice goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    /// The bot's main thread.
    Main,
    /// The side thread of the notice's ticket (made if it isn't yet, taken up
    /// again if the ticket was reopened).
    Side,
}

/// A ticket's side thread, as recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SideState {
    /// There's none yet.
    None,
    Live,
    /// Its ticket was done or cancelled.
    Ended,
}

/// What decides where a notice goes.
#[derive(Debug, Clone, Copy)]
pub struct Facts {
    /// The bot's setting.
    pub enabled: bool,
    /// Whether the notice is about a ticket. Automations, scripts and
    /// the user's messages aren't, and stay in the main thread.
    pub ticket: bool,
    pub side: SideState,
    /// Whether the ticket is done or cancelled now.
    pub ticket_done: bool,
    /// Whether it tells the bot it was assigned the ticket: how the bot first
    /// hears of new work is in its main thread.
    pub first_assignment: bool,
}

pub fn route(facts: Facts) -> Target {
    if !facts.enabled || !facts.ticket {
        return Target::Main;
    }
    match facts.side {
        // A closed ticket's news goes to the main thread; a reopened one gets its thread back.
        SideState::Ended if facts.ticket_done => Target::Main,
        // The first assignment is how the bot hears of new work; a thread to make otherwise.
        SideState::None if facts.ticket_done || facts.first_assignment => Target::Main,
        SideState::Live | SideState::Ended | SideState::None => Target::Side,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts() -> Facts {
        Facts { enabled: true, ticket: true, side: SideState::None, ticket_done: false, first_assignment: false }
    }

    #[test]
    fn a_ticket_notice_goes_to_its_side_thread_made_when_it_isnt_there() {
        assert_eq!(route(facts()), Target::Side);
        assert_eq!(route(Facts { side: SideState::Live, ..facts() }), Target::Side);
    }

    #[test]
    fn with_side_threads_off_everything_goes_to_main() {
        for side in [SideState::None, SideState::Live, SideState::Ended] {
            assert_eq!(route(Facts { enabled: false, side, ..facts() }), Target::Main);
        }
    }

    #[test]
    fn what_is_about_no_ticket_goes_to_main() {
        assert_eq!(route(Facts { ticket: false, side: SideState::Live, ..facts() }), Target::Main);
    }

    #[test]
    fn the_first_assignment_is_heard_in_main_but_a_reassignment_follows_the_side_thread() {
        assert_eq!(route(Facts { first_assignment: true, ..facts() }), Target::Main);
        assert_eq!(route(Facts { first_assignment: true, side: SideState::Live, ..facts() }), Target::Side);
    }

    #[test]
    fn a_closed_ticket_goes_to_main_and_a_reopened_one_gets_its_thread_back() {
        assert_eq!(route(Facts { ticket_done: true, ..facts() }), Target::Main);
        assert_eq!(route(Facts { ticket_done: true, side: SideState::Ended, ..facts() }), Target::Main);
        assert_eq!(route(Facts { side: SideState::Ended, ..facts() }), Target::Side);
    }
}
