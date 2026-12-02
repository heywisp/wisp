use super::*;

#[test]
fn withdraw_is_either_true_and_alone_or_left_out() {
    assert_eq!(withdraw_check(None, true, &[]), Ok(false));
    assert_eq!(withdraw_check(None, false, &[]), Ok(false));
    assert_eq!(withdraw_check(Some(Some(true)), true, &[]), Ok(true));
    assert_eq!(
        withdraw_check(Some(Some(true)), false, &[]),
        Err("give `withdraw` with no other field, or leave it out to ask".to_owned())
    );
    for given in [Some(Some(false)), Some(None)] {
        assert_eq!(
            withdraw_check(given, true, &[]),
            Err("`withdraw` must be true; leave it out to ask".to_owned())
        );
    }
}

#[test]
fn the_withdraw_wording_and_row_are_shared() {
    assert_eq!(
        withdraw_description("your open questions", &[]),
        "Set to true, with no other field, to take your open questions off the user's screen instead of asking."
    );
    assert_eq!(
        withdraw_description("the request", &["id", "description"]),
        "Set to true, with only `id` and `description`, to take the request off the user's screen instead of asking."
    );
    assert_eq!(
        withdraw_check(Some(Some(true)), false, &["id", "description"]),
        Err("give `withdraw` with only `id` and `description`, or leave it out to ask".to_owned())
    );
    let display = withdraw_display("ask_secret", "the box");
    assert_eq!(display.action, Action::Other("ask_secret".to_owned()));
    assert_eq!(display.target, "the box");
    let verbs = display.verbs.unwrap();
    assert_eq!(
        (
            verbs.doing.as_str(),
            verbs.done.as_str(),
            verbs.failed.as_str()
        ),
        ("Withdrawing", "Withdrew", "couldn't withdraw")
    );
}

#[test]
fn the_limit_is_named_once() {
    assert_eq!(limit_words(), "10 minutes");
}
