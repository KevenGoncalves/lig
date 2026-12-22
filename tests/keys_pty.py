#!/usr/bin/env python3
"""Ctrl keys the terminal acts on work when they come as extended key sequences, and programs
that read the keys themselves still get those sequences (issue #89). Run after
cargo build --release: python3 tests/keys_pty.py."""
import os
import pty
import select
import shutil
import signal
import tempfile
import time
import unittest
from pathlib import Path
from fish_pty import BIN

SHELLS = {name: shutil.which(name) for name in ['bash', 'zsh']}


class Keys(unittest.TestCase):
    def start(self, shell):
        if not SHELLS[shell]:
            self.skipTest(f'{shell} is unavailable')
        home = tempfile.mkdtemp(prefix='lig-keys-')
        self.addCleanup(shutil.rmtree, home, True)
        env = {'HOME': home, 'PATH': os.environ['PATH'], 'TERM': 'xterm-256color', 'ZDOTDIR': home,
               'XDG_CONFIG_HOME': f'{home}/config', 'XDG_DATA_HOME': f'{home}/data',
               'XDG_STATE_HOME': f'{home}/state', 'XDG_RUNTIME_DIR': home}
        rc = '.zshrc' if shell == 'zsh' else '.bashrc'
        Path(home, rc).write_text("PS1='ex> '\nPROMPT='ex> '\n")
        # Ubuntu's /etc/zsh/zshrc runs compinit, which may stop to ask about the directories.
        Path(home, '.zshenv').write_text('skip_global_compinit=1\n')
        self.pid, self.fd = pty.fork()
        if self.pid == 0:
            os.chdir(home)
            os.execve(str(BIN), [str(BIN), 'shell', '--shell', SHELLS[shell]], env)
        self.output = b''
        self.addCleanup(self.stop)
        self.expect(b'ex> ')

    def stop(self):
        os.kill(self.pid, signal.SIGKILL)
        os.close(self.fd)
        os.waitpid(self.pid, 0)

    def read(self, timeout):
        if select.select([self.fd], [], [], timeout)[0]:
            data = os.read(self.fd, 65536)
            self.output += data
            for _ in range(data.count(b'\x1b[6n')):
                os.write(self.fd, b'\x1b[1;1R')

    def expect(self, text, timeout=10):
        deadline = time.monotonic() + timeout
        while text not in self.output:
            self.assertLess(time.monotonic(), deadline, (text, self.output))
            self.read(.05)
        self.output = self.output.split(text, 1)[1]

    def run_line(self, line):
        os.write(self.fd, line + b'\r')

    def check_signals(self, shell):
        self.start(shell)
        # Quoted so that the typed line, echoed, isn't taken for the output.
        for key, name in [(b'\x1b[99;5u', b'INT'), (b'\x1b[27;5;99~', b'INT'), (b'\x1b[92;5u', b'QUIT')]:
            self.run_line(b'sh -c \'trap "echo got""-' + name + b'; exit" ' + name
                          + b'; echo rea""dy; while :; do sleep .1; done\'')
            self.expect(b'ready')
            os.write(self.fd, key)
            self.expect(b'got-' + name)
            self.expect(b'ex> ')
        # Ctrl+Z suspends the program: the prompt is back, and the shell has it as a stopped job.
        self.run_line(b'sh -c \'echo rea""dy; exec sleep 60\'')
        self.expect(b'ready')
        os.write(self.fd, b'\x1b[122;5u')
        self.expect(b'ex> ')
        self.run_line(b'kill -9 %1 && echo kil""led')
        self.expect(b'killed')

    def test_bash_foreground_program_gets_the_signals(self):
        self.check_signals('bash')

    def test_zsh_foreground_program_gets_the_signals(self):
        self.check_signals('zsh')

    def test_flow_control_stops_and_starts_the_output(self):
        self.start('bash')
        self.run_line(b"sh -c 'stty ixon; echo rea\"\"dy; while :; do echo tick; sleep .05; done'")
        self.expect(b'ready')
        self.expect(b'tick')
        os.write(self.fd, b'\x1b[115;5u')
        deadline = time.monotonic() + .5
        while time.monotonic() < deadline:
            self.read(.05)
        self.output = b''
        deadline = time.monotonic() + .5
        while time.monotonic() < deadline:
            self.read(.05)
        self.assertNotIn(b'tick', self.output)
        os.write(self.fd, b'\x1b[113;5u')
        self.expect(b'tick')

    def test_program_reading_the_keys_itself_gets_them_unchanged(self):
        self.start('bash')
        self.run_line(b"sh -c 'stty -isig -ixon -icanon -echo; echo rea\"\"dy; exec cat -v'")
        self.expect(b'ready')
        os.write(self.fd, b'\x1b[99;5u\x1b[115;5u')
        self.expect(b'^[[99;5u^[[115;5u')


if __name__ == '__main__':
    unittest.main(verbosity=2)
