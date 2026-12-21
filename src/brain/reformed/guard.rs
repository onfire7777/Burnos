pub(super) fn should_trip_tool_loop_guard_with_config(
    consecutive_error_turns: u32,
    turn_tool_count: usize,
    turn_tool_error_count: u32,
    enabled: bool,
    max_consecutive_error_turns: u32,
    min_failed_calls: u32,
) -> bool {
    if !enabled {
        return false;
    }
    if turn_tool_count == 0 {
        return false;
    }
    if turn_tool_error_count < min_failed_calls {
        return false;
    }
    if turn_tool_error_count != turn_tool_count as u32 {
        return false;
    }
    consecutive_error_turns >= max_consecutive_error_turns
}
