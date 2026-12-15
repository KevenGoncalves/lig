#!/usr/bin/env python3
"""Program resume (OSC 7577, issue #70) with behavior.program_resume on. The test is the
terminal: it gives lig a token, reads the records lig reports with it, and starts lig the way
a record says to resume it. Run after cargo build --release: python3 tests/resume_pty.py."""
import base64
import faulthandler
import hashlib
import json
import os
import pty
import re
import select
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path
from fish_pty import BIN

TOKEN = 'outer-token-of-the-terminal-0123'
# Writes an OSC 7577 report for itself with the token it was given, as Neovim would, then
# stays a moment; or, resumed, writes down its arguments.
HELPER = r'''
import base64, hashlib, json, os, sys, time
if sys.argv[1] == 'report':
    token = os.environ.get('OSC7577_TOKEN', '')
    open('seen-token', 'w').write(token)
    b = lambda s: base64.b64encode(s.encode()).decode()
    body = f"pid={os.getpid()}:time={int(time.time())}:argv={b('nvim')},{b('-S')},{b('/x y')}"
    mac = hashlib.sha256(f"{body}:{token}".encode()).hexdigest()
    with open('/dev/tty', 'w') as tty:
        tty.write(f"\x1b]7577;{body}:mac={mac}\x1b\\")
    time.sleep(1)
else:
    json.dump({'argv': sys.argv[2:], 'file': os.environ.get('LIG_RESUME_FILE')}, open('resumed.json', 'w'))
'''
SHELLS = {name: shutil.which(name) for name in ['zsh', 'bash', 'fish']}


def reports(output, token=TOKEN):
    """The OSC 7577 reports in `output` whose mac `token` makes: (fields, decoded argv)."""
    found = []
    for body in re.findall(rb'\x1b\]7577;([^\x07\x1b]*)(?:\x07|\x1b\\)', output):
        body = body.decode()
        signed, mac = body.rsplit(':mac=', 1)
        if hashlib.sha256(f'{signed}:{token}'.encode()).hexdigest() != mac:
            found.append(({'foreign': body}, None))
            continue
        fields = dict(pair.split('=', 1) for pair in signed.split(':'))
        argv = [base64.b64decode(a).decode() for a in fields['argv'].split(',')] if 'argv' in fields else None
        found.append((fields, argv))
    return found


class Resume(unittest.TestCase):
    def watchdog(self, seconds=60):
        """A test that hangs says where, with what lig drew and logged, and fails the run.
        An alarm, not a thread: forking a pty from a threaded process can deadlock."""
        def fire(*_):
            sys.stderr.write(f'\nWATCHDOG: {self.id()} still running after {seconds}s\n')
            sys.stderr.write(f'output tail: {getattr(self, "output", b"")[-3000:]!r}\n')
            for log in Path(self.home).rglob('lig.log'):
                sys.stderr.write(f'--- {log}\n' + '\n'.join(log.read_text(errors='replace').splitlines()[-80:]) + '\n')
            faulthandler.dump_traceback()
            sys.stderr.flush()
            os._exit(3)
        signal.signal(signal.SIGALRM, fire)
        signal.alarm(seconds)
        self.addCleanup(signal.alarm, 0)

    def start(self, shell, resume=None, enabled=True):
        """lig with `shell`, the way the shell integration starts it, or the way a record says."""
        if not SHELLS[shell]:
            self.skipTest(f'{shell} is unavailable')
        self.home = Path(tempfile.mkdtemp(prefix='lig-resume-'))
        self.watchdog()
        self.addCleanup(shutil.rmtree, self.home, True)
        (self.home / 'runtime').mkdir(mode=0o700)
        (self.home / 'config/lig').mkdir(parents=True)
        (self.home / 'config/lig/config.toml').write_text(f'[behavior]\nprogram_resume = {str(enabled).lower()}\n')
        (self.home / 'helper.py').write_text(HELPER)
        # `lig` on PATH is the lig under test, whatever its file is called.
        (self.home / 'bin').mkdir()
        (self.home / 'bin/lig').symlink_to(BIN)
        env = {'HOME': str(self.home), 'PATH': str(self.home / 'bin') + os.pathsep + os.environ['PATH'],
               'TERM': 'xterm-256color', 'SHELL': SHELLS[shell], 'XDG_RUNTIME_DIR': str(self.home / 'runtime'),
               'XDG_CONFIG_HOME': str(self.home / 'config'), 'XDG_DATA_HOME': str(self.home / 'data'),
               'XDG_STATE_HOME': str(self.home / 'state'), 'ZDOTDIR': str(self.home), 'OSC7577_TOKEN': TOKEN,
               'HISTFILE': str(self.home / 'history'), 'LIG_LOG': '1'}
        if shell == 'zsh':
            (self.home / '.zshenv').write_text('skip_global_compinit=1\n')
            # macOS's /etc/zshrc sets its own HISTFILE.
            (self.home / '.zshrc').write_text(
                "PROMPT='rs> '\nHISTFILE=$HOME/history HISTSIZE=100 SAVEHIST=100\nsetopt inc_append_history\n")
        elif shell == 'bash':
            (self.home / '.bashrc').write_text("PS1='rs> '\nPROMPT_COMMAND='history -a'\n")
        else:
            (self.home / 'config/fish').mkdir(parents=True)
            (self.home / 'config/fish/config.fish').write_text(
                "set -g fish_greeting\nfunction fish_prompt; printf 'rs> '; end\n")
        subprocess.run([BIN, 'install', shell], env=env, check=True, capture_output=True)
        argv = [shell, '-i'] if resume is None else ['lig', 'shell', '--shell', SHELLS[shell], '--', *resume]
        self.pid, self.fd = pty.fork()
        if self.pid == 0:
            os.chdir(self.home)
            os.execve(SHELLS[shell] if resume is None else str(BIN), argv, env)
        # Closed before the wait: on macOS a process exits only once what it wrote to its
        # terminal is read, and nothing reads it any more.
        self.addCleanup(lambda: (os.kill(self.pid, signal.SIGKILL), os.close(self.fd), os.waitpid(self.pid, 0)))
        self.output = b''

    def read_until(self, found, timeout=10):
        deadline = time.monotonic() + timeout
        while not found() and time.monotonic() < deadline:
            if select.select([self.fd], [], [], .05)[0]:
                try:
                    data = os.read(self.fd, 65536)
                except OSError:
                    break
                self.output += data
                for _ in range(data.count(b'\x1b[6n')):
                    os.write(self.fd, b'\x1b[1;1R')
                # fish waits for the terminal to say what it is.
                for _ in range(data.count(b'\x1b[0c')):
                    os.write(self.fd, b'\x1b[?1;2c')
        return found()

    def prompt(self):
        self.assertTrue(self.read_until(lambda: b'rs> ' in self.output), self.output)
        # Past the startup: what the shell's first prompt brings.
        self.read_until(lambda: False, timeout=.5)

    def shown_as(self):
        """lig's argv as `ps` shows it, once the mirror (if any) has had its once-a-second turn."""
        self.read_until(lambda: False, timeout=1.5)
        return subprocess.run(['ps', '-o', 'args=', '-p', str(self.pid)], capture_output=True, text=True).stdout.split()

    def check_relay(self, shell):
        self.start(shell)
        self.prompt()
        os.write(self.fd, f'{sys.executable} helper.py report; echo do""ne\r'.encode())
        self.assertTrue(self.read_until(lambda: b'done\r\n' in self.output), self.output)
        # The program had lig's own token, not the terminal's.
        seen = (self.home / 'seen-token').read_text()
        self.assertNotEqual(seen, TOKEN)
        self.assertRegex(seen, r'^[A-Za-z0-9_-]{22,64}$')
        self.assertTrue(self.read_until(lambda: len(reports(self.output)) >= 2), self.output)
        (first, argv), (second, _) = reports(self.output)[:2]
        # lig's record, not the program's: it resumes lig, whose shell runs the program.
        self.assertEqual(first['pid'], str(self.pid))
        # Paths as the system reports them (macOS: /private/var for /var).
        real = os.path.realpath
        # `lig`, as PATH finds this lig: a trust rule for it outlives upgrades.
        self.assertEqual([*argv[0:3], real(argv[3]), *argv[4:]],
                         ['lig', 'shell', '--shell', real(SHELLS[shell]), '--', 'nvim', '-S', '/x y'])
        self.assertEqual(real(base64.b64decode(first['cwd']).decode()), real(self.home))
        self.assertLessEqual(abs(int(first['time']) - time.time()), 60)
        # The program ended: at the prompt, lig drops the record.
        self.assertEqual((second['pid'], second.get('clear')), (str(self.pid), '1'))
        # Still `lig shell`, as the record says: Rex checks that before it resumes one (#70).
        shown = self.shown_as()
        self.assertIn('--shell', shown)
        self.assertEqual(shown[shown.index('--shell') - 1], 'shell', shown)

    def test_zsh_reports_go_on_to_the_terminal_as_ligs(self):
        self.check_relay('zsh')

    def test_bash_reports_go_on_to_the_terminal_as_ligs(self):
        self.check_relay('bash')

    def test_fish_reports_go_on_to_the_terminal_as_ligs(self):
        self.check_relay('fish')

    def test_off_lig_passes_the_terminals_token_and_reports_through(self):
        self.start('zsh', enabled=False)
        self.prompt()
        os.write(self.fd, f'{sys.executable} helper.py report; echo do""ne\r'.encode())
        self.assertTrue(self.read_until(lambda: b'done\r\n' in self.output), self.output)
        self.assertEqual((self.home / 'seen-token').read_text(), TOKEN)
        # The mirror is on: lig shows itself as the shell.
        self.assertNotIn('--shell', self.shown_as())
        [(fields, argv)] = reports(self.output)
        self.assertNotEqual(fields['pid'], str(self.pid))
        self.assertEqual(argv, ['nvim', '-S', '/x y'])

    def resume(self, shell):
        # python3 by name, from PATH; the helper relative to the cwd lig starts in.
        self.start(shell, resume=['python3', 'helper.py', 'resumed', 'a b', '', '$HOME;x', '*'])
        resumed = self.home / 'resumed.json'
        self.assertTrue(self.read_until(resumed.exists), self.output)
        self.read_until(lambda: False, timeout=.3)
        self.assertEqual(json.loads(resumed.read_text()), {'argv': ['a b', '', '$HOME;x', '*'], 'file': None})
        self.assertEqual(list((self.home / 'runtime').rglob('*.resume')), [])
        # The program ended: at the prompt, lig drops the record it was started for.
        self.assertTrue(self.read_until(lambda: any(f.get('clear') == '1' for f, _ in reports(self.output))),
                        self.output)
        # The line lig typed isn't kept, by the shell or by lig.
        os.write(self.fd, b'echo after\r')
        self.assertTrue(self.read_until(lambda: b'after\r\n' in self.output), self.output)
        self.read_until(lambda: False, timeout=.5)
        histories = list((self.home / 'state').rglob('history*'))
        histories += [self.home / 'history'] if shell != 'fish' else list((self.home / 'data').rglob('*history'))
        for path in histories:
            self.assertNotIn(b'_lig_resume', path.read_bytes(), path)
        # The shell's own history keeps what was typed.
        own = self.home / 'history' if shell != 'fish' else self.home / 'data/fish/fish_history'
        self.assertIn(b'echo after', own.read_bytes())

    def test_zsh_runs_the_resumed_program_at_the_first_prompt(self):
        self.resume('zsh')

    def test_bash_runs_the_resumed_program_at_the_first_prompt(self):
        self.resume('bash')

    def test_fish_runs_the_resumed_program_at_the_first_prompt(self):
        self.resume('fish')


if __name__ == '__main__':
    unittest.main(verbosity=2)
