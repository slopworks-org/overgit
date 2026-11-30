use super::{command, output, run};
use std::{fs, sync::mpsc, thread, time::Duration};

#[test]
fn git_can_return_more_than_a_pipe_of_records_before_input_finishes() -> anyhow::Result<()> {
    let (send, receive) = mpsc::channel();
    thread::spawn(move || {
        let result = (|| -> anyhow::Result<_> {
            let temp = tempfile::tempdir()?;
            run(temp.path(), ["init", "-q"])?;
            fs::write(temp.path().join(".gitignore"), b"draft\n")?;
            let paths = b"./draft\0".repeat(131_072);
            let response = output(
                command(temp.path())
                    .env_remove("GIT_LITERAL_PATHSPECS")
                    .args(["check-ignore", "--no-index", "-z", "--stdin"]),
                Some(&paths),
            )?;
            Ok(response.status.success() && response.stdout == paths)
        })();
        drop(send.send(result));
    });
    assert!(receive.recv_timeout(Duration::from_secs(30))??);
    Ok(())
}
