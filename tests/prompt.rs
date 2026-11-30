use cli_command_kit::Mode;
use std::{fs, io, path::Path};
use workspace_overlay::holders::Process;
use workspace_overlay_cli::prompt;

#[test]
fn partial_affirmative_input_followed_by_native_read_failure_does_not_authorize() {
    use io::Read;
    fs::create_dir_all(".tmp").unwrap();
    let directory = fs::File::open(".tmp").unwrap();
    let bytes = io::Cursor::new(b"yes").chain(directory);
    let mut input = io::BufReader::new(bytes);
    let error = prompt::ask(
        Path::new("/srv/alpha"),
        &[],
        &mut input,
        &mut Vec::new(),
        80,
    )
    .unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::EISDIR));
}

#[test]
fn answers_report_actual_retained_process_and_fit_a_narrow_table() {
    let mut process = Process::open(std::process::id()).unwrap().unwrap();
    process.command = format!("editor {}", "--flag=value ".repeat(40)).into();
    let target = std::env::current_dir().unwrap();
    process.directory = Some(target.clone());
    for (typed, expected) in [
        ("y\n", true),
        (" YES \n", true),
        ("n\n", false),
        ("\n", false),
        ("maybe\n", false),
        ("", false),
    ] {
        let mut shown = Vec::new();
        assert_eq!(
            prompt::ask(
                &target,
                std::slice::from_ref(&process),
                &mut typed.as_bytes(),
                &mut shown,
                60
            )
            .unwrap(),
            expected
        );
        let shown = String::from_utf8(shown).unwrap();
        assert!(shown.contains(&process.pid.to_string()));
        assert!(shown.contains("editor"));
        assert!(shown.contains(&cli_command_kit::display_path(&target)));
        let table = shown
            .split_once("These processes are using it:\n")
            .unwrap()
            .1
            .split_once("Stop these processes")
            .unwrap()
            .0;
        assert!(
            table.lines().all(|line| line.chars().count() <= 60),
            "{shown}"
        );
        assert_eq!(shown.contains("stays mounted"), !expected);
    }
    process.directory = None;
    assert!(
        !prompt::ask(
            Path::new("/srv/alpha"),
            &[process],
            &mut &b"no\n"[..],
            &mut Vec::new(),
            usize::MAX
        )
        .unwrap()
    );
}

#[test]
fn prompting_requires_a_human_at_both_terminals_and_write_failures_propagate() {
    for mode in [Mode::Human, Mode::Agent] {
        for input in [false, true] {
            for output in [false, true] {
                assert_eq!(
                    prompt::available(mode, input, output),
                    mode == Mode::Human && input && output
                );
            }
        }
    }
    assert!(prompt::confirmation(Mode::Agent).is_none());
    // A real read-only descriptor fails writing the initial diagnostic.
    fs::create_dir_all(".tmp").unwrap();
    let temp = tempfile::tempdir_in(".tmp").unwrap();
    fs::write(temp.path().join("readonly"), b"keep").unwrap();
    let mut readonly = fs::File::open(temp.path().join("readonly")).unwrap();
    let error = prompt::ask(
        Path::new("/srv/alpha"),
        &[],
        &mut &b"yes\n"[..],
        &mut readonly,
        0,
    )
    .unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::EBADF));
    struct FlushFailure;
    impl io::Write for FlushFailure {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            Ok(data.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::from_raw_os_error(libc::ENOSPC))
        }
    }
    assert_eq!(
        prompt::ask(
            Path::new("/srv/alpha"),
            &[],
            &mut &b"yes\n"[..],
            &mut FlushFailure,
            80
        )
        .unwrap_err()
        .raw_os_error(),
        Some(libc::ENOSPC)
    );
}

#[test]
fn each_process_takes_at_most_five_lines_and_long_lines_are_cut() {
    let shown = |command: &str, directory: &str, width: usize| {
        let mut process = Process::open(std::process::id()).unwrap().unwrap();
        process.command = command.into();
        process.directory = Some(directory.into());
        let mut next = Process::open(std::process::id()).unwrap().unwrap();
        next.command = "sleep 60".into();
        next.directory = Some("/srv/beta".into());
        let mut output = Vec::new();
        prompt::ask(
            Path::new("/srv/alpha"),
            &[process, next],
            &mut &b"n\n"[..],
            &mut output,
            width,
        )
        .unwrap();
        let output = String::from_utf8(output).unwrap();
        assert!(
            width == 0
                || output.lines().all(|line| line.starts_with('/')
                    || line.starts_with("Stop")
                    || line.chars().count() <= width),
            "{output}"
        );
        assert!(output.contains("sleep 60"), "{output}");
        assert!(!output.contains("hidden"), "{output}");
        output
            .lines()
            .filter(|line| line.starts_with("| "))
            .map(|line| {
                line.split('|')
                    .map(|cell| cell.trim().to_owned())
                    .collect::<Vec<_>>()
            })
            .filter(|cells| cells[1] != "PID" && cells[2] != "sleep 60")
            .map(|cells| [cells[2].clone(), cells[3].clone()])
            .collect::<Vec<_>>()
    };
    let commands = |rows: Vec<[String; 2]>| {
        rows.into_iter()
            .map(|row| row[0].clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        commands(shown("node worker.js", "/srv", 100)),
        ["node worker.js"]
    );
    assert_eq!(
        commands(shown("node -e\ntwo\nthree\nfour\nfive", "/srv", 100)),
        ["node -e", "two", "three", "four", "five"]
    );
    assert_eq!(
        commands(shown("node -e\ntwo\nthree\nfour\nfive\nhidden", "/srv", 0)),
        ["node -e", "two", "three", "four", "five…"]
    );
    let narrow = commands(shown(
        &format!("{}\ntwo\nthree", "long argument ".repeat(20)),
        "/srv/alpha",
        60,
    ));
    assert_eq!(narrow.len(), 3);
    assert!(narrow[0].starts_with("long argument") && narrow[0].ends_with('…'));
    let rows = shown("node", "/srv\ntwo\nthree\nfour\nfive\nhidden", 100);
    assert_eq!(rows.len(), 5);
    assert_eq!(rows[4], ["".to_owned(), "five…".to_owned()]);
    // Two long columns share the width.
    let rows = shown(&"c".repeat(200), &format!("/{}", "d".repeat(200)), 80);
    assert_eq!(rows.len(), 1);
    assert!(rows[0].iter().all(|cell| cell.ends_with('…')));
}
