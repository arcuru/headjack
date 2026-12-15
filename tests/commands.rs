use headjack::get_command;

#[test]
fn first_word_not_argument() {
    assert_eq!(get_command("!bot ", "!bot echo hello"), Some("echo"));
}

#[test]
fn parses_only_prefixed_command_words() {
    for (text, expected) in [
        ("!bot ping", Some("ping")),
        ("!bot \techo\thello world", Some("echo")),
        ("echo hello", None),
        ("!other echo hello", None),
        ("!bot \t", None),
    ] {
        assert_eq!(get_command("!bot ", text), expected, "input: {text:?}");
    }
}
