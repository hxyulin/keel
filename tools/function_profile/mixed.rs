type Input = serde_json::Value;
type Output = serde_json::Result<String>;

const RECORD: &str = r#"[[true,null,false],{"key":{"inner":[1,true]}}]"#;
const COUNT: usize = 8;

fn fixture() -> Input {
    Input::Array(vec![serde_json::from_str(RECORD).unwrap(); COUNT])
}

fn check(result: &Output) {
    let expected = format!("[{}]", vec![RECORD; COUNT].join(","));
    assert_eq!(result.as_ref().unwrap(), &expected);
}
