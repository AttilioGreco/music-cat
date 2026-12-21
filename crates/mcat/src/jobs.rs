use std::io::{self, Write};

use anyhow::Result;

use super::{Connection, escape_controls, number, tag::sections, value};

// The daemon returns at most this many jobs per request.
const PAGE_SIZE: usize = 100;

#[derive(clap::Args)]
pub(super) struct Args {
    /// List the jobs of this batch that need attention
    #[arg(value_name = "BATCH", group = "action")]
    batch: Option<u64>,
    /// Stop a batch
    #[arg(long, value_name = "BATCH", group = "action")]
    stop: Option<u64>,
    /// Resume a stopped batch
    #[arg(long, value_name = "BATCH", group = "action")]
    resume: Option<u64>,
    /// Queue a review or failed job again
    #[arg(long, value_name = "JOB", group = "action")]
    retry: Option<u64>,
}

impl Args {
    pub(super) fn run(self) -> Result<bool> {
        self.run_on(&mut Connection::connect()?, &mut io::stdout().lock())
    }

    fn run_on(self, connection: &mut Connection, out: &mut impl Write) -> Result<bool> {
        if let Some(batch) = self.stop {
            connection.command(&format!("mcat_tag_jobs_stop {batch}"))?;
            writeln!(
                out,
                "Stopped batch {batch}. Resume it with mcat jobs --resume {batch}."
            )?;
        } else if let Some(batch) = self.resume {
            connection.command(&format!("mcat_tag_jobs_resume {batch}"))?;
            writeln!(out, "Resumed batch {batch}.")?;
        } else if let Some(job) = self.retry {
            connection.command(&format!("mcat_tag_jobs_retry {job}"))?;
            writeln!(out, "Job {job} is queued again.")?;
        } else if let Some(batch) = self.batch {
            for status in ["review", "failed"] {
                print_jobs(out, batch, status, &jobs(connection, batch, status)?)?;
            }
        } else {
            print_batches(out, &connection.command("mcat_tag_jobs")?)?;
        }
        Ok(true)
    }
}

fn jobs(connection: &mut Connection, batch: u64, status: &str) -> Result<Vec<String>> {
    let mut all = Vec::new();
    loop {
        let page = connection.command(&format!(
            "mcat_tag_jobs {batch} {status} {}",
            sections(&all, "job: ").count()
        ))?;
        let count = sections(&page, "job: ").count();
        all.extend(page);
        if count < PAGE_SIZE {
            return Ok(all);
        }
    }
}

fn print_batches(out: &mut impl Write, lines: &[String]) -> Result<()> {
    if value(lines, "waiting") == "1" {
        let seconds: u64 = number(lines, "wait_seconds")?;
        writeln!(
            out,
            "Waiting for the metadata service: {} min {} s left. Queued albums continue afterwards.",
            seconds / 60,
            seconds % 60
        )?;
    }
    let mut batches = sections(lines, "batch: ").peekable();
    if batches.peek().is_none() {
        writeln!(out, "No tag batches yet.")?;
    }
    for batch in batches {
        // An undo batch has no albums of its own: its counts would all read zero.
        if let Some(source) = value(batch, "label").strip_prefix("Undo of batch ") {
            write!(
                out,
                "Batch {}: undo of batch {source}",
                value(batch, "batch")
            )?;
            match value(batch, "undo_remaining") {
                "" => writeln!(out)?,
                left => writeln!(out, ", {left} changes left")?,
            }
            continue;
        }
        writeln!(
            out,
            "Batch {} ({}): {} queued, {} running, {} written, {} unchanged, {} to review, {} failed, {} skipped",
            value(batch, "batch"),
            value(batch, "status"),
            value(batch, "queued"),
            value(batch, "running"),
            value(batch, "written"),
            value(batch, "unchanged"),
            value(batch, "review"),
            value(batch, "failed"),
            value(batch, "skipped"),
        )?;
        if !value(batch, "current_album").is_empty() {
            writeln!(
                out,
                "  Now: {}",
                name(
                    value(batch, "current_artist"),
                    value(batch, "current_album")
                )
            )?;
        }
    }
    Ok(())
}

fn print_jobs(out: &mut impl Write, batch: u64, status: &str, lines: &[String]) -> Result<()> {
    let mut jobs = sections(lines, "job: ").peekable();
    if jobs.peek().is_none() {
        writeln!(out, "No {status} jobs in batch {batch}.")?;
    }
    for job in jobs {
        writeln!(
            out,
            "Job {} ({status}): {}",
            value(job, "job"),
            name(value(job, "artist"), value(job, "album"))
        )?;
        writeln!(out, "  {}", escape_controls(value(job, "directory")))?;
        if !value(job, "reason").is_empty() {
            writeln!(out, "  {}", escape_controls(value(job, "reason")))?;
        }
    }
    Ok(())
}

fn name(artist: &str, album: &str) -> String {
    if artist.is_empty() {
        escape_controls(album)
    } else {
        format!("{} – {}", escape_controls(artist), escape_controls(album))
    }
}

#[cfg(test)]
mod tests {
    use std::{io::BufRead, net::TcpListener, thread, time::Duration};

    use clap::Parser;

    use super::*;
    use crate::{Cli, Command};

    fn run_jobs(
        args: &[&str],
        mut response: impl FnMut(&str) -> String + Send,
    ) -> (Result<bool>, String, Vec<String>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        assert_ne!(port, 6600);
        thread::scope(|scope| {
            let server = scope.spawn(move || {
                let (stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut stream = io::BufReader::new(stream);
                writeln!(stream.get_mut(), "OK MPD 0.24.0").unwrap();
                let mut seen = Vec::new();
                let mut line = String::new();
                while stream.read_line(&mut line).unwrap() != 0 {
                    let command = line.strip_suffix('\n').unwrap();
                    writeln!(stream.get_mut(), "{}OK", response(command)).unwrap();
                    seen.push(command.to_owned());
                    line.clear();
                }
                seen
            });
            let cli = Cli::try_parse_from(["mcat", "jobs"].into_iter().chain(args.iter().copied()))
                .unwrap();
            let Command::Jobs(args) = cli.command else {
                panic!("expected jobs command");
            };
            let mut connection = Connection::connect_to("127.0.0.1", port).unwrap();
            let mut out = Vec::new();
            let result = args.run_on(&mut connection, &mut out);
            drop(connection);
            (
                result,
                String::from_utf8(out).unwrap(),
                server.join().unwrap(),
            )
        })
    }

    fn job_page(first: usize, count: usize) -> String {
        (first..first + count)
            .map(|id| format!("job: {id}\ndirectory: d{id}\nartist: A\nalbum: B{id}\n"))
            .collect()
    }

    #[test]
    fn parses_one_action_at_most() {
        for args in [
            &[][..],
            &["3"],
            &["--stop", "3"],
            &["--resume", "3"],
            &["--retry", "9"],
        ] {
            assert!(
                Cli::try_parse_from(["mcat", "jobs"].into_iter().chain(args.iter().copied()))
                    .is_ok(),
                "{args:?}"
            );
        }
        for args in [
            &["3", "--stop", "3"][..],
            &["--stop", "1", "--retry", "2"],
            &["--stop"],
            &["x"],
        ] {
            assert!(
                Cli::try_parse_from(["mcat", "jobs"].into_iter().chain(args.iter().copied()))
                    .is_err(),
                "{args:?}"
            );
        }
        for args in [&["--all"][..], &["--all", "--undo", "3"], &["--all", "dir"]] {
            let parsed =
                Cli::try_parse_from(["mcat", "tag"].into_iter().chain(args.iter().copied()));
            assert_eq!(parsed.is_ok(), args.len() == 1, "{args:?}");
        }
    }

    #[test]
    fn summarizes_batches_and_the_metadata_wait() {
        let (result, out, seen) = run_jobs(&[], |command| {
            assert_eq!(command, "mcat_tag_jobs");
            concat!(
                "waiting: 1\nwait_seconds: 125\n",
                "batch: 2\nstatus: active\nqueued: 590\nrunning: 1\nwritten: 5\nunchanged: 2\nreview: 1\nfailed: 1\nskipped: 0\n",
                "current_directory: x\ncurrent_artist: AC\\DC \"Live\"\ncurrent_album: Back\tin Black\n",
                "batch: 1\nstatus: done\nqueued: 0\nrunning: 0\nwritten: 9\nunchanged: 0\nreview: 0\nfailed: 0\nskipped: 1\nlabel: All albums\n",
            )
            .into()
        });
        assert!(result.unwrap());
        assert_eq!(seen, ["mcat_tag_jobs"]);
        assert_eq!(
            out,
            concat!(
                "Waiting for the metadata service: 2 min 5 s left. Queued albums continue afterwards.\n",
                "Batch 2 (active): 590 queued, 1 running, 5 written, 2 unchanged, 1 to review, 1 failed, 0 skipped\n",
                "  Now: AC\\DC \"Live\" – Back\\tin Black\n",
                "Batch 1 (done): 0 queued, 0 running, 9 written, 0 unchanged, 0 to review, 0 failed, 1 skipped\n",
            )
        );
        let (_, out, _) = run_jobs(&[], |_| "waiting: 0\n".into());
        assert_eq!(out, "No tag batches yet.\n");
        let undo = "status: done\nqueued: 0\nrunning: 0\nwritten: 0\nunchanged: 0\nreview: 0\nfailed: 0\nskipped: 0\nlabel: Undo of batch 1\n";
        let (_, out, _) = run_jobs(&[], |_| {
            format!("waiting: 0\nbatch: 4\n{undo}undo_remaining: 3\nbatch: 3\n{undo}")
        });
        assert_eq!(
            out,
            "Batch 4: undo of batch 1, 3 changes left\nBatch 3: undo of batch 1\n"
        );
    }

    #[test]
    fn lists_every_page_of_review_and_failed_jobs() {
        let (result, out, seen) = run_jobs(&["7"], |command| match command {
            "mcat_tag_jobs 7 review 0" => job_page(0, 100),
            "mcat_tag_jobs 7 review 100" => format!(
                "{}job: 100\ndirectory: q\"\\\nartist: \nalbum: \"Odd\\\"\nreason: no match\\n!\n",
                job_page(101, 0)
            ),
            "mcat_tag_jobs 7 failed 0" => String::new(),
            _ => panic!("unexpected command {command}"),
        });
        assert!(result.unwrap());
        assert_eq!(
            seen,
            [
                "mcat_tag_jobs 7 review 0",
                "mcat_tag_jobs 7 review 100",
                "mcat_tag_jobs 7 failed 0"
            ]
        );
        assert_eq!(out.matches("(review)").count(), 101);
        assert!(out.starts_with("Job 0 (review): A – B0\n  d0\n"), "{out}");
        assert!(
            out.ends_with(
                "Job 100 (review): \"Odd\\\"\n  q\"\\\n  no match\\n!\nNo failed jobs in batch 7.\n"
            ),
            "{out}"
        );
    }

    #[test]
    fn sends_batch_and_job_actions() {
        for (args, command, message) in [
            (
                &["--stop", "4"][..],
                "mcat_tag_jobs_stop 4",
                "Stopped batch 4. Resume it with mcat jobs --resume 4.\n",
            ),
            (
                &["--resume", "4"],
                "mcat_tag_jobs_resume 4",
                "Resumed batch 4.\n",
            ),
            (
                &["--retry", "9"],
                "mcat_tag_jobs_retry 9",
                "Job 9 is queued again.\n",
            ),
        ] {
            let (result, out, seen) = run_jobs(args, |_| String::new());
            assert!(result.unwrap());
            assert_eq!(seen, [command]);
            assert_eq!(out, message);
        }
    }
}
