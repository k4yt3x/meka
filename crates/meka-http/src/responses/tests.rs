use super::*;

/// An answer has one spelling, in a request body and in the schema a client reads; a word
/// that is none of them is refused naming them.
#[test]
fn an_answer_has_its_one_spelling_in_the_body_and_the_schema() {
    let names = ResponseOutcome::ALL.map(ResponseOutcome::name);
    assert_eq!(names, [
        "allow",
        "deny",
        "allow_always",
        "deny_always",
        "accept",
        "decline",
        "cancel"
    ]);
    for outcome in ResponseOutcome::ALL {
        let body: ResponseBody =
            serde_json::from_value(serde_json::json!({"outcome": outcome.name()}))
                .expect("an answer by its name");
        assert_eq!(body.outcome, outcome);
        assert!(
            outcome
                .name()
                .to_uppercase()
                .parse::<ResponseOutcome>()
                .is_err()
        );
    }
    let refused = serde_json::from_value::<ResponseBody>(serde_json::json!({"outcome": "maybe"}))
        .expect_err("not an answer")
        .to_string();
    assert!(refused.contains("allow, deny, allow_always"), "{refused}");
    let schema =
        serde_json::to_value(<ResponseOutcome as utoipa::PartialSchema>::schema()).expect("schema");
    assert_eq!(schema["enum"], serde_json::json!(names));
}
