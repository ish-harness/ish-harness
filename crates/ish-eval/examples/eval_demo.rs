use ish_eval::diff_eval_artifacts;
use serde_json::json;

fn main() {
    let invalid = json!({"artifact_version": 1});
    match diff_eval_artifacts(&invalid, &invalid) {
        Ok(_) => println!("Diff successful"),
        Err(e) => println!("Version validation verified: {e}"),
    }
}
