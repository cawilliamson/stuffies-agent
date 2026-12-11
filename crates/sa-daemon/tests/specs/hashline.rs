//! addressing a line by the hash of its own text (spec 7).

use serde_json::json;

use crate::world::Spec;

/// the hash a hashed line carries, or a panic naming the line.
fn hash_of(line: &str) -> String {
    line.split_once('|')
        .unwrap_or_else(|| panic!("not a hashed line: {line}"))
        .0
        .to_owned()
}

pub(crate) async fn a_file_is_read(world: &mut Spec) {
    world.write_file("addr.txt", "alpha\nbeta\ngamma\n");
    world.call_tool("read", json!({"path": "addr.txt"})).await;
}

pub(crate) fn each_line_is_addressable(world: &mut Spec) {
    let answered = world.answered().to_owned();
    let line = answered.lines().next().expect("a line");
    let (hash, content) = line.split_once('|').expect("hash|content");
    assert_eq!(content, "alpha");
    assert_eq!(hash.len(), 6, "a six character hash: {line:?}");
    assert!(hash.bytes().all(|b| b.is_ascii_hexdigit()), "{line:?}");
    // the same text carries the same address wherever it is.
    let again = sa_core::hashline::hash_line("alpha");
    assert_eq!(hash, again, "the hash is not derived from the content");
}

pub(crate) async fn read_without_hashes(world: &mut Spec) {
    world.write_file("raw.txt", "alpha\nbeta\n");
    world
        .call_tool("read", json!({"path": "raw.txt", "hashline": false}))
        .await;
}

pub(crate) fn the_lines_carry_no_prefix(world: &mut Spec) {
    assert_eq!(world.answered().trim_end(), "alpha\nbeta");
}

pub(crate) async fn an_edit_names_a_shifted_hash(world: &mut Spec) {
    world.write_file("shift.txt", "one\ntwo\nthree\n");
    world.call_tool("read", json!({"path": "shift.txt"})).await;
    let read = world.answered().to_owned();
    let hash = hash_of(read.lines().nth(1).expect("the second line"));
    // a line is inserted above it: the position changed, the text did not.
    world.write_file("shift.txt", "zero\none\ntwo\nthree\n");
    world
        .call_tool(
            "edit",
            json!({"path": "shift.txt", "edits": [{"hash": hash, "content": "TWO"}]}),
        )
        .await;
}

pub(crate) fn the_line_is_replaced(world: &mut Spec) {
    assert!(world.answered().contains("TWO"), "{}", world.answered());
    assert!(world.read_file("shift.txt").contains("TWO"));
}

pub(crate) async fn an_edit_names_a_dead_hash(world: &mut Spec) {
    world.write_file("dead.txt", "one\ntwo\n");
    world
        .call_tool(
            "edit",
            json!({"path": "dead.txt", "edits": [{"hash": "abcdef", "content": "X"}]}),
        )
        .await;
}

pub(crate) fn the_edit_is_refused(world: &mut Spec) {
    assert!(!world.refused().is_empty());
    assert_eq!(world.read_file("dead.txt"), "one\ntwo\n");
}

pub(crate) async fn an_edit_is_refused_stale(world: &mut Spec) {
    world.write_file("stale.txt", "one\ntwo\nthree\n");
    world.call_tool("read", json!({"path": "stale.txt"})).await;
    let read = world.answered().to_owned();
    let hash = hash_of(read.lines().nth(1).expect("the second line"));
    world.write_file("stale.txt", "one\nchanged\nthree\n");
    world
        .call_tool(
            "edit",
            json!({"path": "stale.txt", "edits": [{"hash": hash, "content": "X", "line": 2}]}),
        )
        .await;
}

pub(crate) fn the_result_carries_neighbours(world: &mut Spec) {
    let error = world.refused().to_owned();
    assert!(
        error.contains('|'),
        "no hashed lines in the refusal: {error}"
    );
}

pub(crate) async fn a_refusal_with_no_target(world: &mut Spec) {
    world.write_file("short.txt", "one\ntwo\n");
    world
        .call_tool(
            "edit",
            json!({"path": "short.txt", "edits": [{"hash": "zzzzzz", "content": "X"}]}),
        )
        .await;
}

pub(crate) fn the_whole_file_is_returned(world: &mut Spec) {
    let error = world.refused().to_owned();
    let hashed = error.lines().filter(|line| line.contains('|')).count();
    assert!(hashed >= 2, "the file was not handed back: {error}");
}

pub(crate) async fn an_edit_names_an_ambiguous_hash(world: &mut Spec) {
    world.write_file("same.txt", "same\nsame\nsame\n");
    world.call_tool("read", json!({"path": "same.txt"})).await;
    let read = world.answered().to_owned();
    let hash = hash_of(read.lines().next().expect("a line"));
    world
        .call_tool(
            "edit",
            json!({"path": "same.txt", "edits": [{"hash": hash, "content": "DIFFERENT"}]}),
        )
        .await;
}

pub(crate) fn all_three_positions_named(world: &mut Spec) {
    let error = world.refused().to_owned();
    for line in ["1", "2", "3"] {
        assert!(
            error.contains(line),
            "position {line} is not named: {error}"
        );
    }
}

pub(crate) async fn an_edit_supplies_text(world: &mut Spec) {
    world.write_file("text.txt", "one\ntwo\nthree\n");
    world
        .call_tool(
            "edit",
            json!({"path": "text.txt", "edits": [{"hash": "two", "content": "TWO"}]}),
        )
        .await;
}

pub(crate) fn the_named_line_is_replaced(world: &mut Spec) {
    assert!(
        world.read_file("text.txt").contains("TWO"),
        "{}",
        world.answered()
    );
}

pub(crate) async fn old_carries_a_prefix(world: &mut Spec) {
    world.write_file("prefix.txt", "one\ntwo\n");
    world.call_tool("read", json!({"path": "prefix.txt"})).await;
    let read = world.answered().to_owned();
    let hashed = read.lines().nth(1).expect("the second line").to_owned();
    world
        .call_tool(
            "edit",
            json!({"path": "prefix.txt", "old": hashed, "new": "TWO"}),
        )
        .await;
}

pub(crate) fn the_prefix_is_removed(world: &mut Spec) {
    assert!(
        world.read_file("prefix.txt").contains("TWO"),
        "{}",
        world.answered()
    );
}

pub(crate) async fn old_matches_nothing(world: &mut Spec) {
    world.write_file("near.txt", "one\ntwo\nthree\n");
    world
        .call_tool(
            "edit",
            json!({"path": "near.txt", "old": "two\nnot here\n", "new": "TWO"}),
        )
        .await;
}

pub(crate) fn the_result_shows_the_neighbourhood(world: &mut Spec) {
    let error = world.refused().to_owned();
    assert!(error.contains('|'), "no hashed lines: {error}");
    assert!(error.contains("two"), "the neighbourhood is wrong: {error}");
}

// ---- the scenarios, as tests ----

/// A line is addressable as read
///
/// Requirement: Read renders addressable lines
/// `read` SHALL prefix every line with six hex characters of that line's own sha256 and a `|`
/// separator, so the model can copy the address back verbatim. `read {hashline: false}` SHALL
/// return the raw text.
#[tokio::test(flavor = "multi_thread")]
async fn a_line_is_addressable_as_read() {
    let mut world = crate::world::Spec::default();
    crate::hashline::a_file_is_read(&mut world).await;
    crate::hashline::each_line_is_addressable(&mut world);
}

/// The raw form is one flag away
///
/// Requirement: Read renders addressable lines
/// `read` SHALL prefix every line with six hex characters of that line's own sha256 and a `|`
/// separator, so the model can copy the address back verbatim. `read {hashline: false}` SHALL
/// return the raw text.
#[tokio::test(flavor = "multi_thread")]
async fn the_raw_form_is_one_flag_away() {
    let mut world = crate::world::Spec::default();
    crate::hashline::read_without_hashes(&mut world).await;
    crate::hashline::the_lines_carry_no_prefix(&mut world);
}

/// A moved line is still found
///
/// Requirement: Edit addresses by hash
/// `edit` SHALL accept a list of `{hash, content}` edits and replace the lines those hashes name. A
/// `line` hint MAY be supplied to choose between identical lines and SHALL NOT override the hash.
#[tokio::test(flavor = "multi_thread")]
async fn a_moved_line_is_still_found() {
    let mut world = crate::world::Spec::default();
    crate::hashline::an_edit_names_a_shifted_hash(&mut world).await;
    crate::hashline::the_line_is_replaced(&mut world);
}

/// A changed line is refused
///
/// Requirement: Edit addresses by hash
/// `edit` SHALL accept a list of `{hash, content}` edits and replace the lines those hashes name. A
/// `line` hint MAY be supplied to choose between identical lines and SHALL NOT override the hash.
#[tokio::test(flavor = "multi_thread")]
async fn a_changed_line_is_refused() {
    let mut world = crate::world::Spec::default();
    crate::hashline::an_edit_names_a_dead_hash(&mut world).await;
    crate::hashline::the_edit_is_refused(&mut world);
}

/// A stale hash is answered with the current text
///
/// Requirement: Refusal is actionable
/// A refusal SHALL name what went wrong and return the lines around the line that was meant,
/// hashed, so the retry needs no separate read. A file short enough to show whole SHALL be returned
/// whole when there is nothing to aim at.
#[tokio::test(flavor = "multi_thread")]
async fn a_stale_hash_is_answered_with_the_current_text() {
    let mut world = crate::world::Spec::default();
    crate::hashline::an_edit_is_refused_stale(&mut world).await;
    crate::hashline::the_result_carries_neighbours(&mut world);
}

/// A whole small file is returned
///
/// Requirement: Refusal is actionable
/// A refusal SHALL name what went wrong and return the lines around the line that was meant,
/// hashed, so the retry needs no separate read. A file short enough to show whole SHALL be returned
/// whole when there is nothing to aim at.
#[tokio::test(flavor = "multi_thread")]
async fn a_whole_small_file_is_returned() {
    let mut world = crate::world::Spec::default();
    crate::hashline::a_refusal_with_no_target(&mut world).await;
    crate::hashline::the_whole_file_is_returned(&mut world);
}

/// Identical lines need a hint
///
/// Requirement: Ambiguous and lenient shapes
/// A hash that several identical lines carry SHALL be refused naming each of them, unless a `line`
/// hint selects one. Text SHALL be accepted where a hash belongs, for a model that copied the wrong
/// half of the line. A line number that disagrees with the hash SHALL lose to the hash.
#[tokio::test(flavor = "multi_thread")]
async fn identical_lines_need_a_hint() {
    let mut world = crate::world::Spec::default();
    crate::hashline::an_edit_names_an_ambiguous_hash(&mut world).await;
    crate::hashline::all_three_positions_named(&mut world);
}

/// Copied text is accepted as an address
///
/// Requirement: Ambiguous and lenient shapes
/// A hash that several identical lines carry SHALL be refused naming each of them, unless a `line`
/// hint selects one. Text SHALL be accepted where a hash belongs, for a model that copied the wrong
/// half of the line. A line number that disagrees with the hash SHALL lose to the hash.
#[tokio::test(flavor = "multi_thread")]
async fn copied_text_is_accepted_as_an_address() {
    let mut world = crate::world::Spec::default();
    crate::hashline::an_edit_supplies_text(&mut world).await;
    crate::hashline::the_named_line_is_replaced(&mut world);
}

/// A pasted hashed line matches
///
/// Requirement: Prefixes are addressing, not content
/// A `hhhhhh|` prefix copied back into `old` SHALL be stripped before matching, so a model that
/// pasted a hashed line still matches the file.
#[tokio::test(flavor = "multi_thread")]
async fn a_pasted_hashed_line_matches() {
    let mut world = crate::world::Spec::default();
    crate::hashline::old_carries_a_prefix(&mut world).await;
    crate::hashline::the_prefix_is_removed(&mut world);
}

/// A quote that moved is located
///
/// Requirement: Unmatched text points at the live file
/// When an `old`/`new` edit matches nothing, or matches more than one place, the result SHALL name
/// the count and SHALL show the hashed lines where the quoted text's first line still is, so the
/// model can switch to a hash edit instead of re-reading.
#[tokio::test(flavor = "multi_thread")]
async fn a_quote_that_moved_is_located() {
    let mut world = crate::world::Spec::default();
    crate::hashline::old_matches_nothing(&mut world).await;
    crate::hashline::the_result_shows_the_neighbourhood(&mut world);
}
