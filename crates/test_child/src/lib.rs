//! Child processes of tests, above all of a test process that hosts the in-process node.
//!
//! Once that node boots, SIGCHLD is ignored as in erts (sys.c `erts_sys_unix_later_init`).
//! Linux then reaps an exited child itself, and a blocking `waitpid` on it fails with ECHILD.
//! Darwin also hands the exited child to launchd, but does not wake a parent sleeping in
//! `waitpid` on it: the wait blocks until some other child changes state, which is never while
//! the node's `erl_child_setup` lives. `waitpid` with `WNOHANG` returns ECHILD on both, so the
//! `*_polled` calls poll. Before the node boots they return what the `std::process` calls they
//! replace return.

use std::io::{self, Read};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_millis(5);

/// `Command` calls that wait for the child by polling.
pub trait CommandExt {
    /// `Command::output` with a polling wait: stdin is null and stdout and stderr are captured.
    fn output_polled(&mut self) -> io::Result<Output>;
    /// `Command::status` with a polling wait.
    fn status_polled(&mut self) -> io::Result<ExitStatus>;
}

impl CommandExt for Command {
    fn output_polled(&mut self) -> io::Result<Output> {
        self.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?
            .wait_with_output_polled()
    }

    fn status_polled(&mut self) -> io::Result<ExitStatus> {
        self.spawn()?.wait_polled()
    }
}

/// `Child` calls that wait by polling.
pub trait ChildExt {
    /// `Child::wait`, polling: the exit status, or ECHILD once the kernel reaped the child.
    fn wait_polled(&mut self) -> io::Result<ExitStatus>;
    /// `Child::wait_with_output` with a polling wait.
    fn wait_with_output_polled(self) -> io::Result<Output>;
    /// `wait_polled` that gives up after `limit`: `Ok(None)` when the child still runs.
    fn wait_timeout_polled(&mut self, limit: Duration) -> io::Result<Option<ExitStatus>>;
}

impl ChildExt for Child {
    fn wait_polled(&mut self) -> io::Result<ExitStatus> {
        loop {
            if let Some(status) = self.try_wait()? {
                return Ok(status);
            }
            thread::sleep(POLL);
        }
    }

    fn wait_with_output_polled(mut self) -> io::Result<Output> {
        drop(self.stdin.take());
        let stdout = self
            .stdout
            .take()
            .map(|pipe| read_in_thread(Box::new(pipe)));
        let stderr = self
            .stderr
            .take()
            .map(|pipe| read_in_thread(Box::new(pipe)));
        let status = self.wait_polled()?;
        Ok(Output {
            status,
            stdout: join_reader(stdout),
            stderr: join_reader(stderr),
        })
    }

    fn wait_timeout_polled(&mut self, limit: Duration) -> io::Result<Option<ExitStatus>> {
        let deadline = Instant::now() + limit;
        loop {
            if let Some(status) = self.try_wait()? {
                return Ok(Some(status));
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            thread::sleep(POLL);
        }
    }
}

/// `Command::new("timeout")`: add coreutils `timeout` options, the duration, the program and its
/// arguments as usual. macOS has no `timeout`, so there the same arguments go to a `perl` port of
/// it: `-s`/`--signal`, `-k`/`--kill-after`, `--preserve-status` and `--foreground`, exit status
/// 124 on a timeout and the command's own process group unless `--foreground`.
pub fn timeout() -> Command {
    // By absolute path: some tests give the command a PATH of their own, which `Command` would
    // search instead of this process's.
    #[cfg(target_os = "linux")]
    {
        let program = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .map(|directory| directory.join("timeout"))
            .find(|candidate| candidate.is_file())
            .unwrap_or_else(|| "timeout".into());
        Command::new(program)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let mut command = Command::new("/usr/bin/perl");
        command.args(["-e", TIMEOUT_PL, "--"]);
        command
    }
}

/// coreutils `timeout` (src/timeout.c) for systems without it. The test process ignores SIGCHLD
/// and the ignored disposition is inherited, so it restores the default first: its own
/// `waitpid` must see the command exit.
#[cfg(not(target_os = "linux"))]
const TIMEOUT_PL: &str = r#"
use strict;
use Config;
use POSIX ();
use Time::HiRes ();
$SIG{CHLD} = 'DEFAULT';
my ($signal, $kill_after, $preserve, $foreground) = ('TERM', undef, 0, 0);
while (@ARGV && $ARGV[0] =~ /^-/) {
    my $option = shift @ARGV;
    last if $option eq '--';
    if    ($option eq '-s' || $option eq '--signal')     { $signal = shift @ARGV }
    elsif ($option =~ /^--signal=(.+)$/)                 { $signal = $1 }
    elsif ($option =~ /^-s(.+)$/)                        { $signal = $1 }
    elsif ($option eq '-k' || $option eq '--kill-after') { $kill_after = shift @ARGV }
    elsif ($option =~ /^--kill-after=(.+)$/)             { $kill_after = $1 }
    elsif ($option =~ /^-k(.+)$/)                        { $kill_after = $1 }
    elsif ($option eq '--preserve-status')               { $preserve = 1 }
    elsif ($option eq '--foreground')                    { $foreground = 1 }
    else { print STDERR "timeout: unsupported option $option\n"; exit 125 }
}
sub seconds {
    my ($text) = @_;
    my ($value, $unit) = (defined $text ? $text : '') =~ /^(\d+(?:\.\d*)?)([smhd]?)$/
        or do { print STDERR "timeout: invalid duration\n"; exit 125 };
    return $value * { '' => 1, s => 1, m => 60, h => 3600, d => 86400 }->{$unit};
}
my $duration = seconds(shift @ARGV);
defined $kill_after and $kill_after = seconds($kill_after);
$signal =~ s/^SIG//;
POSIX::setpgid(0, 0) unless $foreground;
my $pid = fork();
defined $pid or do { print STDERR "timeout: fork: $!\n"; exit 125 };
if ($pid == 0) {
    exec { $ARGV[0] } @ARGV;
    POSIX::_exit($!{ENOENT} ? 127 : 126);
}
my $target = $foreground ? $pid : -$$;
my $timed_out = 0;
$SIG{ALRM} = sub {
    if ($timed_out) {
        kill 'KILL', $target;
        return;
    }
    $timed_out = 1;
    $SIG{$signal} = 'IGNORE' unless $foreground || $signal eq 'KILL' || $signal eq '9';
    kill $signal, $target;
    kill 'CONT', $target unless $signal eq 'KILL' || $signal eq '9';
    Time::HiRes::alarm($kill_after) if defined $kill_after;
};
Time::HiRes::alarm($duration) if $duration > 0;
my $reaped;
do { $reaped = waitpid($pid, 0) } while ($reaped == -1 && $!{EINTR});
my $status = $?;
exit 124 if $timed_out && !$preserve;
if ($status & 127) {
    my $number = $status & 127;
    my $name = (split ' ', $Config{sig_name})[$number];
    $SIG{$name} = 'DEFAULT';
    kill $number, $$;
    exit 128 + $number;
}
exit($status >> 8);
"#;

fn read_in_thread(mut pipe: Box<dyn Read + Send>) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = pipe.read_to_end(&mut bytes);
        bytes
    })
}

fn join_reader(reader: Option<thread::JoinHandle<Vec<u8>>>) -> Vec<u8> {
    reader
        .and_then(|reader| reader.join().ok())
        .unwrap_or_default()
}
