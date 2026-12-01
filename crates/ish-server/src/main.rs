use std::path::PathBuf;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|arg| arg == "--help") {
        println!("ish-server [serve] [--host HOST] [--port PORT] [--db PATH] [--ui-dir PATH]\nish-server logs|workflows [--db PATH] [--limit N]\nish-server inspect <trace_id> [--db PATH]\nish-server inspect-workflow <workflow_id> [--db PATH]\nish-server memories [--db PATH]");
        return Ok(());
    }
    let command = args.first().cloned().unwrap_or_else(|| "serve".into());
    if matches!(
        command.as_str(),
        "logs" | "inspect" | "workflows" | "inspect-workflow" | "memories"
    ) {
        return run_inspection_command(&command, args.iter().skip(1).cloned().collect())
            .map_err(Into::into);
    }
    if command != "serve" {
        return Err(format!("unknown command: {command}; use serve, logs, inspect, workflows, inspect-workflow, or memories").into());
    }

    let mut port = std::env::var("ISH_STUDIO_PORT")
        .ok()
        .and_then(|value| value.parse::<u16>().ok())
        .unwrap_or(8080);
    let mut host = std::env::var("ISH_STUDIO_HOST").unwrap_or_else(|_| "127.0.0.1".into());
    let mut db_path =
        std::env::var("ISH_DB_PATH").unwrap_or_else(|_| "ish-control-plane.sqlite3".into());
    let mut ui_dir = std::env::var("ISH_STUDIO_UI_DIR").ok().map(PathBuf::from);
    let mut workspace = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let option_start = if args.first().is_some_and(|arg| arg == "serve") {
        1
    } else {
        0
    };
    let mut option_args = args.iter().skip(option_start).cloned();
    while let Some(option) = option_args.next() {
        match option.as_str() {
            "--ui-dir" => ui_dir = option_args.next().map(PathBuf::from),
            "--port" | "-p" => {
                let value = option_args.next().ok_or("--port requires a value")?;
                port = value.parse::<u16>()?;
            }
            "--host" | "-h" => {
                let value = option_args.next().ok_or("--host requires a value")?;
                host = value;
            }
            "--db" => {
                let value = option_args.next().ok_or("--db requires a value")?;
                db_path = value;
            }
            "--workspace" | "-w" => {
                let value = option_args.next().ok_or("--workspace requires a value")?;
                workspace = PathBuf::from(value);
            }
            other => return Err(format!("unknown serve option: {other}").into()),
        }
    }
    workspace = std::fs::canonicalize(workspace)?;
    let ui_dir = ui_dir.map(|path| {
        if path.is_absolute() {
            path
        } else {
            workspace.join(path)
        }
    });
    let db_path = PathBuf::from(db_path);
    let db_path = if db_path.is_absolute() {
        db_path
    } else {
        workspace.join(db_path)
    };

    let mut server = ish_server::spawn_studio_server_with_ui_dir(
        &host,
        port,
        &db_path.to_string_lossy(),
        &workspace.to_string_lossy(),
        ui_dir.as_deref(),
    )
    .map_err(std::io::Error::other)?;

    println!("ish-server listening at http://{}:{}", host, server.port);
    println!("Workspace: {}", workspace.display());
    println!("API authentication: required (ISH_ADMIN_API_KEY)");
    println!("SQLite control state: {}", db_path.display());
    println!("Press Ctrl-C to stop.");

    tokio::signal::ctrl_c().await?;
    server.stop();
    Ok(())
}

fn run_inspection_command(command: &str, args: Vec<String>) -> Result<(), rusqlite::Error> {
    let mut db =
        std::env::var("ISH_DB_PATH").unwrap_or_else(|_| "ish-control-plane.sqlite3".into());
    let mut positional = Vec::new();
    let mut limit = 10usize;
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--db" => {
                if let Some(value) = iter.next() {
                    db = value;
                }
            }
            "--limit" => {
                if let Some(value) = iter.next() {
                    limit = value.parse().unwrap_or(10);
                }
            }
            _ => positional.push(arg),
        }
    }
    let conn = rusqlite::Connection::open(db)?;
    match command {
        "logs" => {
            println!("Recent Traces\nTRACE ID | AGENT | STATUS | DURATION MS | PROMPT");
            let mut stmt = conn.prepare("SELECT trace_id,agent_name,status,COALESCE(end_time-start_time,0),input_prompt FROM traces ORDER BY start_time DESC LIMIT ?1")?;
            for row in stmt.query_map([limit], |r| Ok((r.get::<_,String>(0)?,r.get::<_,Option<String>>(1)?.unwrap_or_default(),r.get::<_,Option<String>>(2)?.unwrap_or_default(),r.get::<_,f64>(3)?,r.get::<_,Option<String>>(4)?.unwrap_or_default())))? {
                let (id,agent,status,duration,prompt)=row?; println!("{id} | {agent} | {status} | {duration:.1} | {}", prompt.chars().take(40).collect::<String>());
            }
        }
        "inspect" => {
            let id=positional.first().map(String::as_str).unwrap_or("");
            println!("Spans for {id}\nSPAN ID | TYPE | NAME | STATUS | DURATION MS");
            let mut stmt=conn.prepare("SELECT span_id,entity_type,name,duration_ms FROM spans WHERE trace_id=?1 ORDER BY start_time")?;
            for row in stmt.query_map([id],|r|Ok((r.get::<_,String>(0)?,r.get::<_,Option<String>>(1)?.unwrap_or_default(),r.get::<_,Option<String>>(2)?.unwrap_or_default(),r.get::<_,Option<f64>>(3)?.unwrap_or(0.0))))? {let (sid,kind,name,duration)=row?;println!("{sid} | {} | {name} | completed | {duration:.1}",kind.to_uppercase());}
        }
        "workflows" => {
            println!("Workflows\nWORKFLOW ID | STEPS | LAST ACTIVITY");
            let mut stmt=conn.prepare("SELECT workflow_id,COUNT(*),MAX(created_at) FROM step_snapshots GROUP BY workflow_id ORDER BY MAX(created_at) DESC LIMIT ?1")?;
            for row in stmt.query_map([limit],|r|Ok((r.get::<_,String>(0)?,r.get::<_,usize>(1)?,r.get::<_,Option<f64>>(2)?)))? {let (id,count,last)=row?;println!("{id} | {count} | {}",last.map(|v|v.to_string()).unwrap_or_else(||"-".into()));}
        }
        "inspect-workflow" => {
            let id=positional.first().map(String::as_str).unwrap_or("");
            println!("Workflow {id}\nSTEP | STATUS | DURATION MS | OUTPUT");
            let mut stmt=conn.prepare("SELECT step_name,status,duration_ms,COALESCE(output_payload,error,'') FROM step_snapshots WHERE workflow_id=?1 ORDER BY created_at")?;
            for row in stmt.query_map([id],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,Option<f64>>(2)?.unwrap_or(0.0),r.get::<_,String>(3)?)))? {let (step,status,duration,out)=row?;println!("{step} | {status} | {duration:.1} | {}",out.chars().take(40).collect::<String>());}
        }
        "memories" => println!(
            "This SQLite database stores traces and workflow state; MemoryStore is process-local and is not stored in this database."
        ),
        _ => unreachable!(),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::run_inspection_command;
    use rusqlite::Connection;

    #[test]
    fn sqlite_inspection_commands_run_against_control_plane_schema() {
        let path =
            std::env::temp_dir().join(format!("ish-server-inspect-{}.sqlite", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let connection = Connection::open(&path).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE traces(trace_id TEXT, agent_name TEXT, status TEXT, end_time REAL, start_time REAL, input_prompt TEXT);
                 CREATE TABLE spans(span_id TEXT, trace_id TEXT, entity_type TEXT, name TEXT, duration_ms REAL, start_time REAL);
                 CREATE TABLE step_snapshots(workflow_id TEXT, created_at REAL, step_name TEXT, status TEXT, duration_ms REAL, output_payload TEXT, error TEXT);
                 INSERT INTO traces VALUES ('trace-1','agent','completed',2.0,1.0,'hello');
                 INSERT INTO spans VALUES ('span-1','trace-1','tool','read_file',1.0,1.0);
                 INSERT INTO step_snapshots VALUES ('flow-1',1.0,'step-1','completed',2.0,'{}',NULL);",
            )
            .unwrap();
        drop(connection);
        let args = vec!["--db".to_string(), path.to_string_lossy().into_owned()];
        for (command, extra) in [
            ("logs", vec![]),
            ("inspect", vec!["trace-1".into()]),
            ("workflows", vec![]),
            ("inspect-workflow", vec!["flow-1".into()]),
            ("memories", vec![]),
        ] {
            let mut command_args = args.clone();
            command_args.extend(extra);
            run_inspection_command(command, command_args).unwrap();
        }
        std::fs::remove_file(path).unwrap();
    }
}
