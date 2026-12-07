use super::{occlusion_change, WindowEvent, XdgWindowState as State};

#[test]
fn configure_reports_only_suspension_edges() {
    // Include ordinary focus and size changes, repeated suspended configures, and
    // restoration without focus. Each configure sees the previous configure for this window.
    let states = [
        State::ACTIVATED,
        State::empty(),
        State::MAXIMIZED,
        State::SUSPENDED | State::MAXIMIZED,
        State::SUSPENDED,
        State::empty(),
        State::ACTIVATED,
    ];
    let mut previous = None;
    let mut events = Vec::new();
    for current in states {
        events.extend(occlusion_change(previous, current));
        previous = Some(current);
    }
    assert_eq!(events, [WindowEvent::Occluded(true), WindowEvent::Occluded(false)]);
}

#[test]
fn a_new_toplevel_can_start_suspended() {
    assert_eq!(occlusion_change(None, State::SUSPENDED), Some(WindowEvent::Occluded(true)));
    assert_eq!(occlusion_change(None, State::empty()), None);
}
