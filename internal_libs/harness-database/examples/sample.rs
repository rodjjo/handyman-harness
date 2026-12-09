use harness_client::api::Message;
use harness_database::Database;

fn main() {
    let root = "temp/harness-db-sample";
    let _ = std::fs::remove_dir_all(root);
    let db = Database::new(root).unwrap();
    let ws = db.create_workspace("My Project", "/home/user/projects/my-app").unwrap();

    let wp = db.root().join(format!("workspace_{}.yaml", ws.id));
    println!("=== {} ===", wp.display());
    println!("{}", std::fs::read_to_string(&wp).unwrap());

    let mut s = db.create_session(&ws.id, "Refactor help").unwrap();
    s.model = Some("gpt-4o".to_string());
    s.messages.push(Message::user("Refactor this file"));
    s.messages.push(Message::assistant(Some("Sure, let me look.".to_string())));
    db.save_session(&s).unwrap();

    let sf = db.root().join(&ws.id).join(format!("session_{}.yaml", s.id));
    println!("=== {} ===", sf.display());
    println!("{}", std::fs::read_to_string(&sf).unwrap());

    println!("=== directory layout ===");
    for entry in std::fs::read_dir(root).unwrap() {
        let e = entry.unwrap();
        if e.path().is_dir() {
            for se in std::fs::read_dir(e.path()).unwrap() {
                println!("{}", se.unwrap().path().display());
            }
        }
    }
    let _ = std::fs::remove_dir_all(root);
}
