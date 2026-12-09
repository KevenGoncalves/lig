#!/usr/bin/env python3
"""Linux PTY regression tests. Run after cargo build --release: python3 tests/fish_pty.py."""
import os
import pty
import re
import select
import signal
import shutil
import subprocess
import tempfile
import time
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
BIN = Path(os.environ.get('LIG_TEST_BIN', ROOT / 'target/release/lig')).resolve()
FISH = shutil.which('fish')
# The key the test configs bind to write the command line to $HOME/buffer.
BUFFER_KEY = b'\x1b[24~'
POPUP = '╭'.encode()

def fish_quote(value):
    return "'" + str(value).replace('\\', '\\\\').replace("'", "\\'") + "'"

class Fish:
    def __init__(self, wrapped=False, vi=False, shell=None, extra_config="", disabled=False, complete_commands=False, after_config="",
                 lig_config="", specs=None, terminal_type='xterm-256color'):
        shell = shell or FISH
        if not shell:
            raise unittest.SkipTest('fish is unavailable')
        kind = Path(shell).name
        self.tmp = tempfile.TemporaryDirectory(prefix='lig-fish-test-')
        self.home = Path(self.tmp.name)
        self.env = dict(os.environ, HOME=str(self.home), XDG_CONFIG_HOME=str(self.home / 'config'),
                        XDG_DATA_HOME=str(self.home / 'data'), XDG_STATE_HOME=str(self.home / 'state'),
                        XDG_RUNTIME_DIR=str(self.home / 'runtime'),
                        PATH=str(BIN.parent) + os.pathsep + os.environ.get('PATH', ''),
                        SHELL=shell, TERM=terminal_type, LIG_INSERT_FILE=str(self.home / 'insert'),
                        LIG_QUERY_FILE=str(self.home / 'query'), LIG_LOG='1', TMPDIR=str(self.home / 'tmp'))
        for key in ['LIG_DISABLE', 'LIG_TTY', 'LIG_PID', 'INSIDE_EMACS']:
            self.env.pop(key, None)
        (self.home / 'runtime').mkdir(mode=0o700)
        (self.home / 'tmp').mkdir()
        if disabled:
            self.env['LIG_DISABLE'] = '1'
        self.config = self.home / 'config/fish/config.fish'
        if kind != 'fish':
            self.config = self.home / ('.bashrc' if kind == 'bash' else '.zshrc')
            self.env['ZDOTDIR'] = str(self.home)
        self.config.parent.mkdir(parents=True, exist_ok=True)
        self.config.write_text("set -g fish_greeting\nfunction fish_prompt; printf 'test> '; end\nfor mode in default insert visual; bind -M $mode f12 'commandline --current-buffer > \"$HOME/buffer\"'; end\n" +
                               ('fish_vi_key_bindings\n' if vi else ''))
        if kind == 'bash':
            self.config.write_text("PS1='test> '\nbind -x '\"\\e[24~\": printf \"%s\\n\" \"$READLINE_LINE\" > \"$HOME/buffer\"'\n")
        elif kind == 'zsh':
            (self.home / '.zshenv').write_text('skip_global_compinit=1\n')
            self.config.write_text(extra_config + "\nPROMPT='test> '\n__test_buffer() { print -r -- \"$BUFFER\" > \"$HOME/buffer\"; }\nzle -N __test_buffer\nbindkey '^[[24~' __test_buffer\n")

        if complete_commands:
            lig_config = '[behavior]\ncomplete_commands = true\n' + lig_config
        # lig's own config and user specs ({name: JSON text}), read when the session starts.
        if lig_config or specs:
            (self.home / 'config/lig/specs').mkdir(parents=True)
            (self.home / 'config/lig/config.toml').write_text(lig_config)
            for name, spec in (specs or {}).items():
                (self.home / f'config/lig/specs/{name}.json').write_text(spec)
        if wrapped:
            subprocess.run([BIN, 'install', kind], env=self.env, check=True, capture_output=True)
        if after_config:
            with self.config.open('a') as config:
                config.write(after_config)
        self.pid, self.fd = pty.fork()
        if self.pid == 0:
            if wrapped:
                os.execve(shell, [kind, '-i'], self.env)
            self.env['LIG_TTY'] = os.ttyname(0)
            os.execve(shell, ['fish', '-i', '-C', f'source {fish_quote(ROOT / "shell/post.fish")}'], self.env)
        self.wrapped = wrapped
        self.snapshot_id = 0
        self.output = b''
        self.wait_for(lambda: b'test> ' in self.output)

    def read(self, duration=.16):
        result = b''
        until = time.monotonic() + duration
        while time.monotonic() < until:
            if select.select([self.fd], [], [], .02)[0]:
                try:
                    part = os.read(self.fd, 65536)
                except OSError:
                    break
                if not part:
                    break
                result += part
                self.answer(part)
        result = result.replace(b'\r\n', b'\n')
        self.output = getattr(self, 'output', b'') + result
        return result

    # Terminal queries and the answers fish (and lig) wait for before reading input.
    QUERIES = {b'\x1b[0c': b'\x1b[?1;2c', b'\x1b[6n': b'\x1b[1;1R'}

    def answer(self, part):
        """Answer each query once, also when it arrives split between two reads."""
        self.raw = getattr(self, 'raw', b'') + part
        self.answered = getattr(self, 'answered', {})
        for query, reply in self.QUERIES.items():
            count = self.raw.count(query)
            for _ in range(count - self.answered.get(query, 0)):
                os.write(self.fd, reply)
            self.answered[query] = count

    def send(self, data):
        os.write(self.fd, data.encode() if isinstance(data, str) else data)
        return self.read()

    # Generous: CI's macOS runners can be slow; the waits end as soon as the state is there.
    def wait_for(self, predicate, timeout=10):
        deadline = time.monotonic() + timeout
        while not predicate():
            if time.monotonic() >= deadline:
                raise AssertionError(f'timed out waiting for shell state; output: {self.output[-1500:]!r}\n{self.log()}')
            self.read(.02)

    def log(self):
        """The end of lig's log (macOS keeps it in $TMPDIR, Linux in the state folder)."""
        logs = [p for p in self.home.rglob('lig.log')]
        return 'lig.log:\n' + '\n'.join(l for p in logs for l in p.read_text(errors='replace').splitlines()[-40:])

    def wait_popup(self, text, start=0):
        """`text` in lig's popup (fish's grey autosuggestion can show the same text)."""
        self.wait_for(lambda: POPUP in self.output[start:] and text.encode() in self.plain(start))

    def plain(self, start=0):
        return re.sub(rb'\x1b\[[0-?]*[ -/]*[@-~]', b'', self.output[start:])

    def wait_text(self, text, start=0):
        if isinstance(text, str):
            text = text.encode()
        self.wait_for(lambda: text in re.sub(rb'\x1b\[[0-?]*[ -/]*[@-~]', b'', self.output[start:]))
        return self.output[start:]

    def snapshot(self):
        self.snapshot_id += 1
        (self.home / 'query').write_text(str(self.snapshot_id))
        start = len(self.output)
        os.kill(self.pid, signal.SIGUSR1)
        prefix = f'\x1b]6973;Q;{self.snapshot_id};'.encode()
        self.wait_for(lambda: prefix in self.output[start:] and b'\x07' in self.output[start:].split(prefix, 1)[1])
        return re.findall(re.escape(prefix) + rb'(.*?)\x07', self.output[start:], re.S)

    def snapshot_until(self, predicate, timeout=10):
        """Ask again until the reply shows the wanted state (fish may still be opening a pager)."""
        deadline = time.monotonic() + timeout
        while True:
            messages = self.snapshot()
            if predicate(messages) or time.monotonic() >= deadline:
                return messages
            self.read(.1)

    def buffer(self):
        path = self.home / 'buffer'
        path.unlink(missing_ok=True)
        # F12, not a control key: macOS's tty swallows ^O (and ^C, …) while fish runs a command.
        # Sent again if it gets no answer: one that arrives while fish still waits for its
        # startup queries' replies can be lost.
        for attempt in range(4):
            os.write(self.fd, BUFFER_KEY)
            try:
                self.wait_for(lambda: path.exists() and path.stat().st_size > 0, timeout=3)
                break
            except AssertionError:
                if attempt == 3:
                    raise
        return path.read_text().strip()

    def assert_buffer(self, expected):
        """The command line is `expected`; if not, say what the terminal and lig saw."""
        actual = self.buffer()
        if actual != expected:
            raise AssertionError(f'{actual!r} != {expected!r}; output: {self.output[-2000:]!r}\n{self.log()}')

    def clear(self):
        """Empty the command line, checked: a Ctrl+C can get lost while fish runs a binding."""
        deadline = time.monotonic() + 10
        while True:
            self.send(b'\x03')
            if self.buffer() == '':
                return
            if time.monotonic() >= deadline:
                raise AssertionError(f'the command line stayed {self.buffer()!r}')

    def insert(self, payload, expected=None):
        if expected is None:
            state = next(message for message in self.snapshot() if message.startswith(b'B;')).decode()
            _, cursor, buffer = state.split(';', 2)
            expected = buffer[:int(cursor)]
        delete, back, text = payload.split(';', 2)
        (self.home / 'insert').write_text(f'{delete};{back};{len(expected)};{expected}{text}')
        return self.send(b'\x1b[24;8~')

    def close(self, status=0):
        # Checked like any other clear: a lost Ctrl+C would leave `exit` typed after the line.
        try:
            self.clear()
        except AssertionError:
            self.send(b'\x03')
        self.send(f'exit {status}\r')
        deadline = time.monotonic() + 10
        exit_status = None
        while time.monotonic() < deadline:
            self.read(.02)
            found, result = os.waitpid(self.pid, os.WNOHANG)
            if found:
                exit_status = os.waitstatus_to_exitcode(result)
                break
        # Closed before the wait: on macOS a process exits only once what it wrote to its
        # terminal is read, and nothing reads it any more.
        if exit_status is None:
            os.kill(self.pid, signal.SIGKILL)
        os.close(self.fd)
        if exit_status is None:
            os.waitpid(self.pid, 0)
        self.tmp.cleanup()
        if exit_status is None:
            raise AssertionError('shell did not exit')
        return exit_status

class FishTests(unittest.TestCase):
    def setUp(self):
        self.fish = Fish(vi=self._testMethodName == 'test_vi_modes')

    def tearDown(self):
        self.fish.close()

    def test_buffer_unicode_and_midline(self):
        self.fish.send('echo café🙂 tail')
        self.assertIn('B;15;echo café🙂 tail'.encode(), self.fish.snapshot())
        self.fish.send(b'\x1b[D' * 5)
        self.assertIn('B;10;echo café🙂 tail'.encode(), self.fish.snapshot())
        self.assertIn('B;10;echo café🙂 tail'.encode(), self.fish.snapshot())

    def test_multiline_and_trailing_newlines(self):
        self.fish.send(b'\x1b[200~echo a\n\n\x1b[201~')
        self.assertIn(b'B;8;echo a\n\n', self.fish.snapshot())
        self.fish.insert('0;0;X')
        self.assertIn(b'B;9;echo a\n\nX', self.fish.snapshot())

    def test_insert_suffix_back_and_no_execution(self):
        self.fish.send('echo café tail')
        self.fish.send(b'\x1b[D' * 5)
        self.fish.insert('4;1;hello')
        self.assertIn(b'B;9;echo hello tail', self.fish.snapshot())
        self.assertFalse((self.fish.home / 'executed').exists())
        self.fish.clear()
        self.fish.send('touch ')
        self.fish.insert(f'0;0;{self.fish.home}/executed')
        self.assertFalse((self.fish.home / 'executed').exists())
        self.fish.send(b'\r')
        self.assertTrue((self.fish.home / 'executed').exists())

    def test_stale_insertion_leaves_the_buffer_unchanged(self):
        self.fish.send('git che')
        output = self.fish.insert('2;0;checkout', expected='git ch')
        self.assertIn(b'\x1b]6973;J\x07', output)
        self.assertIn(b'B;7;git che', self.fish.snapshot())

    def test_invalid_payload(self):
        self.fish.send('echo safe')
        self.fish.insert('bad;0;danger')
        self.assertIn(b'B;9;echo safe', self.fish.snapshot())

    def test_vi_modes(self):
        self.fish.send('echo test')
        self.assertIn(b'B;9;echo test', self.fish.snapshot())
        self.fish.send(b'\x1b')
        # Fish waits a moment to tell Esc from Alt+key.
        self.assertIn(b'H', self.fish.snapshot_until(lambda m: b'H' in m))
        self.fish.send('i')
        self.assertTrue(any(m.startswith(b'B;') for m in self.fish.snapshot_until(lambda m: b'H' not in m)))
        self.fish.insert('0;0;X')
        self.assertTrue(any(b'X' in m for m in self.fish.snapshot()))

    def test_history_and_pager(self):
        self.fish.send('echo previous\r')
        self.fish.send(b'\x1b[A')
        self.assertIn(b'H', self.fish.snapshot_until(lambda m: b'H' in m))
        self.fish.clear()
        self.fish.send('git --')
        self.fish.send(b'\t\t')
        self.assertIn(b'H', self.fish.snapshot_until(lambda m: b'H' in m))

    def test_autosuggestion_and_mode_switch(self):
        self.fish.send('echo autosuggestion_test\r')
        self.fish.send('echo autosuggestion_')
        self.fish.snapshot()
        self.fish.send(b'\x1b[C')
        self.assertIn(b'B;24;echo autosuggestion_test', self.fish.snapshot())
        self.fish.clear()
        start = len(self.fish.output)
        self.fish.send('fish_vi_key_bindings\r')
        # The next prompt: its key bindings (lig's insert key too) are in place.
        self.fish.wait_for(lambda: re.search(rb'\x1b\]6973;R;[0-9]+\x07', self.fish.output[start:]))
        self.fish.send('echo switch')
        self.fish.insert('0;0;X')
        self.assertIn(b'B;12;echo switchX', self.fish.snapshot())

    def test_multiline_payload_and_control_sanitizing(self):
        self.fish.send('echo tail')
        self.fish.send(b'\x1b[D' * 4)
        self.fish.insert('0;0;"café;🙂"\n')
        self.assertIn('B;14;echo "café;🙂"\ntail'.encode(), self.fish.snapshot())
        self.fish.clear()
        self.fish.insert('0;0;echo A\x07B\x1bC')
        self.assertIn(b'B;10;echo A B C', self.fish.snapshot())

    def test_finish_and_cwd(self):
        start = len(self.fish.output)
        self.fish.send('cd /tmp\r')
        # R comes last, once fish's prompt event has sent everything else.
        self.fish.wait_for(lambda: re.search(rb'\x1b\]6973;R;[0-9]+\x07', self.fish.output[start:]))
        out = self.fish.output[start:]
        self.assertIn(b'\x1b]6973;F\x07', out)
        self.assertIn(b'\x1b]6973;C;/tmp\x07', out)
        self.assertRegex(out, rb'\x1b\]6973;R;[0-9]+\x07')

class WrappedTests(unittest.TestCase):
    def test_toggle_only_completion(self):
        shell = FISH or shutil.which('zsh') or shutil.which('bash')
        spec = '{"name":"dotpick","args":{"name":"path","template":"filepaths","isVariadic":true}}'
        fish = Fish(wrapped=True, shell=shell,
                    lig_config='[behavior]\ntoggle_only = true\ncomplete_commands = true\n',
                    after_config='cd "$HOME"\n', specs={'dotpick': spec})
        try:
            (fish.home / '.hidden-choice').write_text('')
            (fish.home / '.ssh').mkdir()
            start = len(fish.output)
            fish.send('car')
            fish.read(.35)
            self.assertNotIn(POPUP, fish.output[start:], fish.plain(start))
            fish.clear()

            start = len(fish.output)
            fish.send('dotpick .hid')
            fish.read(.35)
            self.assertNotIn(POPUP, fish.output[start:], fish.plain(start))
            fish.send(b'\x00')
            fish.wait_popup('.hidden-choice', start)
            # Picking a file closes the popup, and that ends the toggle: the next word doesn't
            # bring it back.
            start = len(fish.output)
            fish.send('\r')
            fish.wait_for(lambda: b'hidden-choice' in fish.plain(start))
            fish.read(.3)
            start = len(fish.output)
            fish.send(' ')
            fish.read(.35)
            self.assertNotIn(POPUP, fish.output[start:], fish.plain(start))
            fish.clear()

            start = len(fish.output)
            fish.send('cd .ss')
            fish.read(.35)
            self.assertNotIn(POPUP, fish.output[start:], fish.plain(start))
            fish.send(b'\x00')
            fish.wait_popup('.ssh/', start)
            fish.clear()

            start = len(fish.output)
            fish.send('git ch')
            fish.read(.35)
            self.assertNotIn(POPUP, fish.output[start:], fish.plain(start))

            fish.send(b'\x00')
            fish.wait_popup('checkout', start)

            start = len(fish.output)
            fish.send('e')
            fish.wait_popup('checkout', start)

            fish.send(b'\x00')
            fish.read(.2)
            start = len(fish.output)
            fish.send('r')
            fish.read(.35)
            self.assertNotIn(POPUP, fish.output[start:], fish.plain(start))

            fish.send(b'\x03')
            start = len(fish.output)
            fish.send('printf toggle-only-ok > "$HOME/result"\r')
            fish.wait_for(lambda: (fish.home / 'result').exists())
            self.assertNotIn(POPUP, fish.output[start:], fish.plain(start))
        finally:
            fish.close()

    def test_wrap_around_goes_from_the_first_suggestion_to_the_last(self):
        """With `behavior.wrap_around` (#68), Up on the first suggestion selects the last; without
        it, Up there closes the popup and leaves the line as typed."""
        spec = '{"name":"wrapme","args":{"name":"word","suggestions":["one","two","three"]}}'
        # `buffer()` reads the line stripped: `wrapme ` as typed is `wrapme`.
        cases = [(False, 1, 'wrapme'), (True, 1, 'wrapme three'), (True, 2, 'wrapme two')]
        for wrap, ups, line in cases:
            with self.subTest(wrap_around=wrap, ups=ups):
                fish = Fish(wrapped=True, specs={'wrapme': spec},
                            lig_config=f'[behavior]\nwrap_around = {str(wrap).lower()}\n')
                try:
                    start = len(fish.output)
                    fish.send('wrapme ')
                    fish.wait_popup('three', start)
                    for _ in range(ups):
                        fish.send(b'\x1b[A')
                    if wrap:
                        fish.send(b'\r')  # picks the selected one; it doesn't run the line
                    fish.assert_buffer(line)
                finally:
                    fish.close()

    def test_picking_what_is_typed_closes_the_popup(self):
        """#73: Enter on `wrapcl` with `wrapcl` typed changed nothing, and the popup came back
        for the same line with the first item selected; now it closes, and Enter runs the line."""
        shell = os.environ.get('LIG_TEST_ZSH') or shutil.which('zsh')
        if not shell:
            self.skipTest('zsh is unavailable')
        term = Fish(wrapped=True, shell=shell, lig_config='[behavior]\ncomplete_commands = true\n',
                    after_config='wrapcl() { echo WRAPCL-""RAN; }\nwrapclx() { :; }\n')
        try:
            start = len(term.output)
            term.send('wrapcl')
            term.wait_popup('wrapclx', start)
            # Down and back Up: `wrapcl` is selected, and Enter picks it.
            term.send(b'\x1b[B')
            term.send(b'\x1b[A')
            start = len(term.output)
            term.send(b'\r')
            term.read(.6)
            self.assertNotIn(POPUP, term.output[start:], term.plain(start))
            term.assert_buffer('wrapcl')
            start = len(term.output)
            term.send(b'\r')
            term.wait_text('WRAPCL-RAN', start)
        finally:
            term.close()

    def test_missing_snapshot_reply_recovers_without_a_new_prompt(self):
        hook = r"""
functions --erase __lig_report
function __lig_report --on-signal USR1
    set -l request (string collect < "$LIG_QUERY_FILE")
    if not set -q __test_dropped
        set -g __test_dropped 1
        return
    end
    printf '\e]6973;Q;%s;B;%s;%s\a' "$request" (commandline --cursor) (commandline | string collect --allow-empty) >/dev/tty
    printf %s "$request" > "$HOME/request-id"
end
"""
        fish = Fish(wrapped=True, after_config=hook)
        try:
            fish.send('git ch')
            fish.wait_popup('checkout')
            request = fish.home / 'request-id'
            fish.wait_for(lambda: request.exists() and request.read_text() != '')
            self.assertGreater(int(request.read_text()), 1)
        finally:
            fish.close()

    def test_fish_started_inside_another_shell(self):
        zsh = os.environ.get('LIG_TEST_ZSH') or shutil.which('zsh')
        if not zsh:
            self.skipTest('zsh is unavailable')
        term = Fish(wrapped=True, shell=zsh)
        try:
            config = term.home / 'config/fish/config.fish'
            config.parent.mkdir(parents=True, exist_ok=True)
            config.write_text("set -g fish_greeting\nfunction fish_prompt; printf 'nested> '; end\n"
                              "bind f12 'commandline --current-buffer > \"$HOME/buffer\"'\n")
            subprocess.run([BIN, 'install', 'fish'], env=term.env, check=True, capture_output=True)
            start = len(term.output)
            term.send('fish\r')
            term.wait_for(lambda: b'nested> ' in term.output[start:])
            start = len(term.output)
            term.send('git ch')
            term.wait_popup('checkout', start)
            term.send(b'\t')
            term.send(b'\r')
            self.assertEqual(term.buffer(), 'git cherry-pick')
            term.clear()
            # Back at zsh's prompt once the nested fish (and its lig) are gone.
            start = len(term.output)
            term.send('exit\r')
            term.wait_text('test> ', start)
        finally:
            term.close()

    def test_fast_enter_uses_the_updated_buffer(self):
        fish = Fish(wrapped=True)
        try:
            for _ in range(8):
                fish.clear()
                start = len(fish.output)
                fish.send('git ch')
                fish.wait_popup('checkout', start)
                # Enter arrives in a separate read before the snapshot reply.
                os.write(fish.fd, b'e')
                time.sleep(.002)
                os.write(fish.fd, b'\r')
                fish.read(.25)
                fish.assert_buffer('git checkout')
        finally:
            fish.close()

    def test_commands_subcommands_and_flags(self):
        fish = Fish(wrapped=True, complete_commands=True)
        try:
            for prefix, expected in [('car', 'cargo'), ('cargo bu', 'cargo build'),
                                     ('cargo build --rel', 'cargo build --release')]:
                fish.clear()
                start = len(fish.output)
                fish.send(prefix)
                fish.wait_popup(expected.split()[-1], start)
                fish.send(b'\r')
                fish.assert_buffer(expected)
        finally:
            fish.close()

    def test_reloading_config_continues_after_the_hook(self):
        fish = Fish(wrapped=True, after_config='set -q __test_count; or set -g __test_count 0\nset -g __test_count (math $__test_count + 1)\n')
        try:
            fish.send('source "$XDG_CONFIG_HOME/fish/config.fish"; printf %s $__test_count > "$HOME/reloads"\r')
            path = fish.home / 'reloads'
            fish.wait_for(path.exists)
            self.assertEqual(path.read_text(), '2')
        finally:
            fish.close()

    def test_disabled_session(self):
        fish = Fish(wrapped=True, disabled=True, after_config='printf reached > "$HOME/after-post"\n')
        try:
            fish.send('printf %s "$LIG_TTY" > "$HOME/tty"; functions -q __lig_report; echo $status > "$HOME/hook_status"\r')
            self.assertEqual((fish.home / 'after-post').read_text(), 'reached')
            self.assertEqual((fish.home / 'tty').read_text(), '')
            self.assertEqual((fish.home / 'hook_status').read_text().strip(), '1')
        finally:
            fish.close()

    def test_options_and_quoted_path_with_suffix(self):
        fish = Fish(wrapped=True)
        try:
            start = len(fish.output)
            fish.send('cargo build --rel')
            fish.wait_popup('--release', start)
            fish.send(b'\r')
            self.assertEqual(fish.buffer(), 'cargo build --release')
            fish.clear()
            target = fish.home / 'space file'
            target.touch()
            start = len(fish.output)
            fish.send(f'cat {fish.home}/spa tail')
            fish.send(b'\x1b[D' * 5)
            fish.wait_popup('space file', start)
            fish.send(b'\r')
            buffer = fish.buffer()
            self.assertTrue(buffer.endswith(' tail'), buffer)
            # Let fish parse the arguments without running cat.
            parsed = subprocess.run([FISH, '--no-config', '-c', f'set -l args {buffer[4:]}; printf "%s\\n" $args'],
                                    env=fish.env, check=True, capture_output=True).stdout.decode().splitlines()
            self.assertEqual(parsed, [str(target), 'tail'])
        finally:
            fish.close()

    def test_popup_and_acceptance(self):
        fish = Fish(wrapped=True)
        try:
            start = len(fish.output)
            fish.send('git ch')
            fish.wait_popup('checkout', start)
            fish.send(b'\x1b')  # dismiss
            start = len(fish.output)
            fish.send(b'\x00')  # manual toggle
            fish.wait_popup('checkout', start)
            # Tab selects; Enter accepts without running the command.
            fish.send(b'\t')
            fish.send(b'\r')
            fish.assert_buffer('git cherry-pick')
            fish.clear()
            alive = fish.home / 'alive'
            fish.send('printf %s WRAPPER_ALIVE > "$HOME/alive"\r')
            fish.wait_for(lambda: alive.exists() and alive.read_text() == 'WRAPPER_ALIVE')
            # Written whole, then moved into place: the file is there once doctor is done.
            doctor = fish.home / 'doctor'
            fish.send('lig doctor > "$HOME/doctor.part"; mv "$HOME/doctor.part" "$HOME/doctor"\r')
            fish.wait_for(doctor.exists)
            self.assertIn('[ok  ] this terminal is running inside lig', doctor.read_text())
        finally:
            fish.close()

    def test_enter_runs_commands_picks_and_runs(self):
        # fish can turn down an insertion, so lig's Enter waits for the line the insertion
        # makes before it runs it.
        spec = '{"name": "jump", "args": {"name": "place", "suggestions": ["alpha", "beta"]}}'
        fish = Fish(wrapped=True, after_config='function jump; echo "JUMPED:$argv[1]"; end\n',
                    lig_config='[behavior]\nenter_runs_commands = ["jump"]\n', specs={'jump': spec})
        try:
            start = len(fish.output)
            fish.send('jump al')
            fish.wait_popup('alpha', start)
            start = len(fish.output)
            fish.send(b'\r')
            fish.wait_for(lambda: b'JUMPED:alpha' in fish.plain(start))
        finally:
            fish.close()

    def test_typing_keeps_the_popup_on_screen(self):
        fish = Fish(wrapped=True)
        try:
            start = len(fish.output)
            fish.send('git ch')
            fish.wait_popup('checkout', start)
            start = len(fish.output)
            fish.send('e')
            fish.read(.3)
            # Every frame lig finishes after the key still has the popup in it.
            frames = fish.output[start:].split(b'\x1b[?2026l')[:-1]
            self.assertTrue(frames)
            for frame in frames:
                self.assertIn('╭'.encode(), frame)
        finally:
            fish.close()

@unittest.skipUnless(FISH, 'fish is unavailable')
class CliTests(unittest.TestCase):
    def test_noninteractive_config_continues_after_the_hook(self):
        with tempfile.TemporaryDirectory(prefix='lig-config-test-') as directory:
            home = Path(directory)
            env = dict(os.environ, HOME=directory, XDG_CONFIG_HOME=str(home / 'config'), SHELL=FISH)
            env.pop('LIG_TTY', None)
            subprocess.run([BIN, 'install', 'fish'], env=env, check=True, capture_output=True)
            config = home / 'config/fish/config.fish'
            with config.open('a') as file:
                file.write('printf reached > "$HOME/after-post"\n')
            for disabled in ['', '1']:
                env['LIG_DISABLE'] = disabled
                (home / 'after-post').unlink(missing_ok=True)
                subprocess.run([FISH, '-c', 'true'], env=env, check=True)
                self.assertEqual((home / 'after-post').read_text(), 'reached')

    def test_install_uninstall_and_noninteractive(self):
        with tempfile.TemporaryDirectory(prefix='lig-config-test-') as directory:
            home = Path(directory)
            env = dict(os.environ, HOME=directory, XDG_CONFIG_HOME=str(home / 'custom'), SHELL=FISH)
            env.pop('LIG_TTY', None)
            config = home / 'custom/fish/config.fish'
            config.parent.mkdir(parents=True)
            original = "# personal config\nset -g greeting 'hello'\n\n"
            config.write_text(original)
            for attempt in range(2):
                subprocess.run([BIN, 'install'], env=env, check=True, capture_output=True)
                if attempt == 0:
                    installed = config.read_text()
                else:
                    self.assertEqual(config.read_text(), installed)
            self.assertEqual(config.with_name('config.fish.lig-backup').read_text(), original)
            report = subprocess.run([BIN, 'doctor'], env=env, check=True, capture_output=True).stdout
            self.assertIn(str(config).encode(), report)
            subprocess.run([FISH, '-c', 'test -z "$LIG_TTY"; and not functions -q __lig_report'], env=env, check=True)
            subprocess.run([BIN, 'uninstall', 'fish'], env=env, check=True, capture_output=True)
            self.assertEqual(config.read_text(), original)

if __name__ == '__main__':
    unittest.main(verbosity=2)
