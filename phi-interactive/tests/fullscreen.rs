#![cfg(unix)]

use std::{fs, process::Command};

#[test]
fn transcript_viewer_navigates_without_leaving_fullscreen() {
    run_transcript_viewer("browse");
}

#[test]
fn transcript_viewer_resets_mouse_folding_without_changing_chat() {
    run_transcript_viewer("mouse");
}

#[test]
fn transcript_shortcut_respects_newly_focused_menu() {
    run_transcript_viewer("remapped-toggle");
}

#[test]
fn fullscreen_click_opens_file_with_or_without_osc8() {
    run_transcript_viewer("file");
    run_transcript_viewer("file-no-osc");
}

#[test]
fn transcript_viewer_exports_expanded_rows_to_native_scrollback() {
    run_transcript_viewer("scrollback");
}

#[test]
fn transcript_viewer_opens_expanded_rows_in_visual_or_editor() {
    run_transcript_viewer("visual");
    run_transcript_viewer("editor");
}

#[test]
fn runtime_mode_switch_and_session_navigation_keep_terminal_in_sync() {
    run_transcript_viewer("modes");
}

#[test]
fn configured_fullscreen_can_return_to_classic_without_persisting() {
    run_transcript_viewer("startup-fullscreen");
}

#[test]
fn transcript_viewer_yields_to_permission_without_leaving_fullscreen() {
    run_transcript_viewer("permission");
}

#[test]
fn transcript_viewer_keeps_the_selected_child_when_closed() {
    run_transcript_viewer("child");
}

#[test]
fn child_activities_follow_latest_run() {
    run_transcript_viewer("child-activity");
}

#[test]
fn workspace_trust_prompt_clears_primary_rows() {
    run_transcript_viewer("workspace-trust");
}

fn run_transcript_viewer(scenario: &str) {
    let root = tempfile::tempdir().unwrap();
    let config = root.path().join("config");
    fs::create_dir(&config).unwrap();
    let mut settings = serde_json::json!({
        "defaultProvider": "local", "defaultModel": "test",
        "memory": {"enabled": false}, "sandbox": {"enabled": false},
        "permission": {"bash": "ask", "tools": {"agent": "allow", "write": "allow"}},
        "extensions": ["!*.lua"], "hooks": {"trust": [format!("-{}", root.path().display())]}
    });
    if scenario == "startup-fullscreen" {
        settings["tuiMode"] = serde_json::json!("fullscreen");
    }
    if scenario == "workspace-trust" {
        settings.as_object_mut().unwrap().remove("hooks");
    }
    let settings_path = config.join("settings.json");
    let settings = settings.to_string();
    fs::write(&settings_path, &settings).unwrap();
    if scenario == "remapped-toggle" {
        fs::write(
            config.join("keybindings.json"),
            r#"{"bindings":[
                {"context":"global","bindings":{"ctrl+k":"app:toggleBlocks","ctrl+o":null}},
                {"context":"slash_menu","bindings":{"ctrl+k":null}}
            ]}"#,
        )
        .unwrap();
    }
    if matches!(scenario, "child" | "child-activity") {
        let agents = root.path().join(".phi/agents");
        fs::create_dir_all(&agents).unwrap();
        fs::write(
            agents.join("probe.md"),
            "---\nname: probe\ndescription: Viewer probe\nmodel: child\n---\nFollow the request.",
        )
        .unwrap();
    }
    let output = Command::new("python3")
        .args(["-c", TERMINAL_VIEWER, env!("CARGO_BIN_EXE_phi"), scenario])
        .current_dir(root.path())
        .env("PHI_CONFIG_DIR", &config)
        .env("PHI_SESSION_DIR", root.path().join("sessions"))
        .env("PHI_OFFLINE", "1")
        .env("PHI_CLEAR_ON_SHRINK", "0")
        .env("TERM", "xterm-256color")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{scenario}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    if scenario == "startup-fullscreen" {
        assert_eq!(fs::read_to_string(settings_path).unwrap(), settings);
    }
}

const TERMINAL_VIEWER: &str = r#"
import fcntl, http.server, json, os, pathlib, pty, re, select, shlex, signal, struct, sys, termios, threading, time
scenario = sys.argv[2]
file_osc8 = scenario != 'file-no-osc'
if not file_osc8:
    scenario = 'file'
entered_provider = threading.Event()
release_provider = threading.Event()
entered_child = threading.Event()
release_child = threading.Event()
entered_followup = threading.Event()
release_followup = threading.Event()

def tool_call(name, arguments, call_id='viewer-tool'):
    return {'tool_calls': [{'index': 0, 'id': call_id, 'type': 'function',
                            'function': {'name': name, 'arguments': json.dumps(arguments)}}]}, 'tool_calls'

class Provider(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        last_message = request['messages'][-1]
        if request['model'] == 'child':
            if 'viewer-child-followup' in json.dumps(request['messages']):
                entered_followup.set()
                assert release_followup.wait(25)
                self.send_error(http.HTTPStatus.BAD_REQUEST, 'follow-up failed')
                return
            entered_child.set()
            assert release_child.wait(25)
            delta, finish = {'content': 'viewer-child-output'}, 'stop'
        elif last_message['role'] == 'user' and 'viewer-reassign' in str(last_message.get('content', '')):
            followup = 'viewer-child-followup'
            if 'viewer-reassign-again' in str(last_message['content']):
                followup += '-again'
            delta, finish = tool_call('Agent', {'action': 'message', 'recipient': 'probe',
                                              'content': followup}, followup)
        elif any(msg['role'] == 'tool' for msg in request['messages']):
            marker = 'permission-turn-finished' if scenario == 'permission' else 'viewer-parent-output'
            delta, finish = {'content': marker}, 'stop'
        elif any(msg['role'] == 'user' and 'viewer-second-prompt' in str(msg.get('content', ''))
                 for msg in request['messages']):
            message = '\n\n'.join([f'assistant output {i}' for i in range(20)] + ['viewer-tail'])
            delta, finish = {'content': message}, 'stop'
        else:
            entered_provider.set()
            assert release_provider.wait(25)
            if scenario == 'permission':
                delta, finish = tool_call('Bash', {'command': 'printf viewer-permission'})
            elif scenario in ('child', 'child-activity'):
                args = {'action': 'create', 'role': 'probe', 'prompt': 'viewer-child-prompt'}
                if scenario == 'child-activity':
                    args['alias'] = 'probe'
                delta, finish = tool_call('Agent', args)
            elif scenario == 'file':
                delta, finish = tool_call('Write', {'path': 'viewer file.txt', 'content': 'original file content'})
            else:
                delta, finish = {'content': 'viewer-first-reply'}, 'stop'
        event = {'id': 'viewer', 'model': 'test', 'choices': [{'delta': delta, 'finish_reason': finish}]}
        body = f'data: {json.dumps(event)}\n\ndata: [DONE]\n\n'.encode()
        self.send_response(http.HTTPStatus.OK)
        self.send_header('Content-Type', 'text/event-stream')
        self.send_header('Content-Length', str(len(body)))
        self.end_headers()
        self.wfile.write(body)

server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Provider)
apis = {'openai': 'openai-responses', 'anthropic': 'anthropic-messages', 'google': 'gemini-generate-content',
        'deepseek': 'deepseek-chat', 'openai-codex': 'openai-codex-responses',
        'openrouter': 'openai-completions', 'local': 'openai-completions'}
models = {'providers': {name: {'api': api, 'baseUrl': f'http://127.0.0.1:{server.server_port}/v1',
                               'models': {model: {'contextWindow': 128000} for model in ('test', 'child')}} for name, api in apis.items()}}
(pathlib.Path(os.environ['PHI_CONFIG_DIR']) / 'models.json').write_text(json.dumps(models))
if scenario in ('visual', 'editor'):
    # A path with a space and a command argument exercise shell-style editor settings.
    editor = pathlib.Path('editor fixture.py').resolve()
    editor.write_text("""import pathlib, sys, termios
assert sys.argv[1] == '--fixture', sys.argv
assert termios.tcgetattr(0)[3] & termios.ICANON, 'editor started in raw mode'
path = pathlib.Path(sys.argv[2])
pathlib.Path('editor-path.txt').write_text(str(path))
pathlib.Path('editor-capture.txt').write_bytes(path.read_bytes())
print('viewer-editor-ran', flush=True)
""")
    command = shlex.join([sys.executable, str(editor), '--fixture'])
    os.environ['VISUAL'] = command if scenario == 'visual' else ''
    os.environ['EDITOR'] = 'false' if scenario == 'visual' else command
elif scenario == 'file':
    opener_dir = pathlib.Path('openers').resolve()
    opener_dir.mkdir()
    for name in ('xdg-open', 'open'):
        opener = opener_dir / name
        opener.write_text('#!/bin/sh\nprintf "%s\n" "$1" > opened-uri.tmp\nmv opened-uri.tmp opened-uri.txt\n')
        opener.chmod(0o755)
    os.environ['PATH'] = str(opener_dir) + os.pathsep + os.environ['PATH']
    os.environ['PHI_HYPERLINKS'] = '1' if file_osc8 else '0'
    os.environ['VISUAL'] = os.environ['EDITOR'] = 'false'

pid, terminal = pty.fork()
if pid == 0:
    # Leave enough chat rows to see the entire expanded mouse fixture.
    height = {'child': 24, 'mouse': 20}.get(scenario, 16)
    fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack('HHHH', height, 100, 0, 0))
    tools = {'permission': ['--tools', 'Bash'], 'child': ['--tools', 'Agent'],
             'child-activity': ['--tools', 'Agent'], 'file': ['--tools', 'Write']}.get(scenario, ['--no-tools'])
    persistence = [] if scenario == 'modes' else ['--no-session']
    os.execv(sys.argv[1], [sys.argv[1], '--local', '--no-context-files', *persistence, *tools])
threading.Thread(target=server.serve_forever, daemon=True).start()
output = b''
begin, end = b'\x1b[?2026h', b'\x1b[?2026l'
enter_alt, leave_alt = b'\x1b[?1049h', b'\x1b[?1049l'
capture_drag, release_drag = b'\x1b[?1002h', b'\x1b[?1002l'
transcript_bar = b'j/k scroll'
ctrl_o = b'\x0f'
csi = re.compile(rb'\x1b\[[0-?]*[ -/]*[@-~]')
osc8 = re.compile(rb'\x1b\]8;;[^\x1b]*\x1b\\')
row_start = re.compile(rb'\x1b\[(\d+);(\d+)H')
screen_switch = re.compile(rb'\x1b\[\?1049[hl]')

def send(data):
    os.write(terminal, data)

def wait_for(predicate, offset=0):
    global output
    deadline = time.monotonic() + 10
    while not predicate(output[offset:]):
        assert time.monotonic() < deadline, (viewport_rows(), output[-3000:])
        if select.select([terminal], [], [], 0.05)[0]:
            try:
                chunk = os.read(terminal, 65536)
            except OSError as error:
                raise AssertionError(output[-6000:]) from error
            assert chunk, output[-6000:]
            previous_end = len(output)
            output += chunk
            # Classic mode can query the cursor. Handle a query split across reads.
            if b'\x1b[6n' in output[max(0, previous_end - 3):]:
                send(b'\x1b[1;1R')
    return output[offset:]

def viewport_rows():
    # Fullscreen paints send changed rows only. Rebuild from complete frames since
    # the most recent alternate-screen entry, ignoring cursor-only moves.
    _, entered, active = output.rpartition(enter_alt)
    if not entered or leave_alt in active:
        return {}
    rows = {}
    for paint in active.split(end)[:-1]:
        _, started, paint = paint.rpartition(begin)
        if not started:
            continue
        if b'\x1b[2J' in paint:
            rows.clear()
        parts = row_start.split(paint)
        for row, col, body in zip(parts[1::3], parts[2::3], parts[3::3]):
            text = csi.sub(b'', osc8.sub(b'', body)).rstrip()
            if col == b'1' and (text or b'\x1b[2K' in body or b'\x1b[0m' in body):
                rows[int(row)] = text
    return rows

def wait_view(condition, offset=0):
    return wait_for(lambda data: end in data and condition(viewport_rows()), offset)

def wait_classic(text, offset):
    painted = wait_for(lambda data: end in data and text in csi.sub(b'', data.rsplit(end, 1)[0]), offset)
    assert not screen_switch.search(painted), painted

def contains(rows, text):
    return any(text in line for line in rows.values())

def update(key, condition, switches=()):
    offset = len(output)
    send(key)
    painted = wait_view(condition, offset)
    assert tuple(screen_switch.findall(painted)) == switches, painted
    return viewport_rows()

def click_row(text, condition):
    row, line = next((row, line) for row, line in viewport_rows().items() if text in line)
    col = len(line.split(text)[0].decode()) + 1
    return update(b'\x1b[<0;%d;%dM\x1b[<0;%d;%dm' % (col, row, col, row), condition)

def drag_and_check(text):
    before = viewport_rows()
    row, line = next((row, line) for row, line in before.items() if text in line)
    col = len(line.split(text)[0].decode()) + 1
    offset = len(output)
    send(b'\x1b[<0;%d;%dM\x1b[<32;%d;%dM' % (col, row, col + 2, row))
    selected = b'\x1b[7m' + text[:3]
    painted = wait_for(lambda data: end in data and selected in data, offset)
    assert not screen_switch.search(painted) and viewport_rows() == before, painted
    # Releasing at the press cell clears the highlight but must not click.
    update(b'\x1b[<0;%d;%dm' % (col, row), lambda rows: rows == before)


def open_transcript():
    return update(ctrl_o, lambda rows: contains(rows, transcript_bar) and not contains(rows, b'viewer-draft'))

def close_transcript(key, content=b'viewer-draft', switches=()):
    return update(key, lambda rows: not contains(rows, transcript_bar) and contains(rows, content), switches)

def submit(data):
    send(b'\x1b[200~' + data + b'\x1b[201~\r')

def assert_expanded(text):
    markers = (b'viewer-first-prompt', b'last-hidden-row', b'viewer-first-reply',
               b'viewer-second-prompt', b'viewer-tail')
    cursor = 0
    for marker in markers:
        position = text.find(marker, cursor)
        assert position >= 0, (marker, text)
        cursor = position + len(marker)
    assert b'viewer-draft' not in text and transcript_bar not in text, text

def quit_ui():
    offset = len(output)
    send(b'\x03\x03')
    return wait_for(lambda data: b'\x1b[?2004l' in data, offset)

try:
    startup = wait_for(lambda data: b'\x1b[?2004h' in data and end in data)
    if scenario == 'workspace-trust':
        assert not screen_switch.search(startup), startup
        assert b'Workspace trust' in startup, startup
        offset = len(output)
        send(b'\r')
        stopped = b'\x1b[?2004l'
        handoff = wait_for(lambda data: stopped in data and end in data.split(stopped, 1)[1], offset)
        cleanup, main_ui = handoff.split(stopped, 1)
        assert b'\x1b[2K' in cleanup and end in cleanup, cleanup
        assert not screen_switch.search(handoff) and b'\x1b[3J' not in cleanup, handoff
        assert b'Workspace trust' not in main_ui, main_ui
        quit_ui()
        sys.exit(0)
    if scenario == 'startup-fullscreen':
        assert screen_switch.findall(startup) == [enter_alt] and capture_drag in startup, startup
        update(b'/tui\r', lambda rows: contains(rows, b'TUI: fullscreen'))
        offset = len(output)
        send(b'/tui classic\r')
        resumed = wait_for(lambda data: leave_alt in data and end in data.split(leave_alt, 1)[1], offset)
        assert screen_switch.findall(resumed) == [leave_alt] and release_drag in resumed, resumed
        offset = len(output)
        send(b'/tui\r')
        wait_classic(b'TUI: classic', offset)
        exited = quit_ui()
        assert not screen_switch.search(exited) and b'\r\n' in exited, exited
        sys.exit(0)
    assert not screen_switch.search(startup) and capture_drag not in startup, startup
    if scenario == 'modes':
        offset = len(output)
        send(b'/tui\r')
        wait_classic(b'TUI: classic', offset)
        offset = len(output)
        send(b'\x1b[200~/tui fullscreen\x1b[201~')
        wait_classic(b'/tui fullscreen', offset)
        offset = len(output)
        send(b'\r')
    else:
        offset = len(output)
        send(b'/tui fullscreen\r')
    entered = wait_view(bool, offset)
    assert screen_switch.findall(entered) == [enter_alt], entered
    if scenario == 'remapped-toggle':
        remapped = b'\x0b'
        update(b'/' + remapped + b'tui\r', lambda rows: contains(rows, b'TUI: fullscreen'))
        update(b'viewer-draft' + ctrl_o + b'x', lambda rows: contains(rows, b'viewer-draftx'))
        update(remapped, lambda rows: contains(rows, transcript_bar))
        close_transcript(remapped, b'viewer-draftx')
        sys.exit(0)
    if scenario == 'modes':
        parked = entered.split(enter_alt, 1)[0]
        assert b'\x1b[2K' in parked and b'\x1b[3J' not in parked, parked
        assert b'/tui fullscreen' not in csi.sub(b'', parked), parked
    prompt = b'\n'.join([b'viewer-first-prompt'] + [f'input {i}'.encode() for i in range(6)] + [b'last-hidden-row'])
    if scenario == 'modes':
        update(b'/tui\r', lambda rows: contains(rows, b'TUI: fullscreen'))
        offset = len(output)
        send(b'/tui classic\r')
        switched = wait_for(lambda data: leave_alt in data and end in data.split(leave_alt, 1)[1], offset)
        assert screen_switch.findall(switched) == [leave_alt] and release_drag in switched, switched
        offset = len(output)
        send(b'/tui\r')
        wait_classic(b'TUI: classic', offset)
        offset = len(output)
        submit(prompt)
        wait_for(lambda _: entered_provider.is_set())
        release_provider.set()
        wait_classic(b'viewer-first-reply', offset)
        # History from the classic editor must be visible after switching back.
        offset = len(output)
        send(b'/tui fullscreen\r')
        restored = wait_view(lambda rows: contains(rows, b'viewer-first-reply'), offset)
        assert screen_switch.findall(restored) == [enter_alt], restored
        update(b'/tui\r', lambda rows: contains(rows, b'TUI: fullscreen'))
        open_transcript()
        # A reply can paint before the turn ends; /rewind requires an idle Agent.
        update(b'q', lambda rows: not contains(rows, transcript_bar) and not contains(rows, b'Cooking'))
        update(b'/rewind\r', lambda rows: contains(rows, b'rewind conversation'))
        update(b'\r', lambda rows: contains(rows, b'Navigated to selected point'))
        update(b'/new\r', lambda rows: contains(rows, b'new session started')
               and not contains(rows, b'viewer-first-prompt'))
        update(b'/resume\r', lambda rows: contains(rows, b'enter resume'))
        update(b'\r', lambda rows: contains(rows, b'resumed session') and contains(rows, b'viewer-first-reply'))
        update(b'/tui\r', lambda rows: contains(rows, b'TUI: fullscreen'))
        exited = quit_ui()
        assert screen_switch.findall(exited) == [leave_alt], exited
        assert b'\x1b[2K' not in exited.split(leave_alt, 1)[1], exited
    else:
        submit(prompt)
        wait_for(lambda _: entered_provider.is_set())
        if scenario == 'child-activity':
            release_provider.set()
            wait_for(lambda _: entered_child.is_set())
            release_child.set()
            wait_view(lambda rows: contains(rows, b'viewer-parent-output'))
            def agent_status(rows, status):
                return any(b'[agent] probe' in line and status in line for line in rows.values())
            update(b'/tasks\r', lambda rows: agent_status(rows, b'completed'))
            update(b'\x1b', lambda rows: not contains(rows, b'[agent] probe'))
            submit(b'viewer-reassign')
            wait_for(lambda _: entered_followup.is_set())
            update(b'/tasks\r', lambda rows: agent_status(rows, b'running'))
            offset = len(output)
            release_followup.set()
            wait_view(lambda rows: agent_status(rows, b'failed'), offset)
            update(b'\x1b', lambda rows: not contains(rows, b'[agent] probe'))
            entered_followup.clear()
            release_followup.clear()
            submit(b'viewer-reassign-again')
            wait_for(lambda _: entered_followup.is_set())
            update(b'/tasks\r', lambda rows: agent_status(rows, b'running'))
            update(b'\x04', lambda rows: agent_status(rows, b'interrupted'))
            release_followup.set()
        elif scenario == 'child':
            release_provider.set()
            wait_for(lambda _: entered_child.is_set())
            update(b'/tasks\r', lambda rows: contains(rows, b'[agent] probe'))  # Opens Activities.
            offset = len(output)
            send(b'\r')
            release_child.set()
            wait_view(lambda rows: contains(rows, b'viewer-child-output'), offset)
            view = open_transcript()
            assert contains(view, b'viewer-child-output') and not contains(view, b'viewer-parent-output'), view
            close_transcript(b'\x1b', b'viewer-child-output')
            view = open_transcript()
            assert contains(view, b'viewer-child-output') and not contains(view, b'viewer-parent-output'), view
            close_transcript(ctrl_o, b'viewer-child-output')
            update(b'\x1b', lambda rows: contains(rows, b'viewer-parent-output'))
            update(b'draftx', lambda rows: contains(rows, b'draftx'))
        elif scenario == 'permission':
            update(b'viewer-draft', lambda rows: contains(rows, b'viewer-draft'))
            open_transcript()
            offset = len(output)
            release_provider.set()
            prompted = wait_view(lambda rows: contains(rows, b'Allow once') and not contains(rows, transcript_bar), offset)
            assert not screen_switch.search(prompted), prompted
            # Ctrl+O must not reopen the transcript while the prompt owns input.
            # Escape must reach the prompt and deny the invocation.
            update(ctrl_o + b'\x1b', lambda rows: contains(rows, b'permission-turn-finished')
                   and not contains(rows, transcript_bar))
            update(b'x', lambda rows: contains(rows, b'viewer-draftx'))
        elif scenario == 'file':
            offset = len(output)
            release_provider.set()
            wait_view(lambda rows: contains(rows, b'viewer-parent-output'), offset)
            chat = update(b'viewer-draft', lambda rows: contains(rows, b'viewer-draft'))
            uri = pathlib.Path('viewer file.txt').resolve().as_uri()
            link = b'\x1b]8;;' + uri.encode() + b'\x1b\\viewer file.txt\x1b]8;;\x1b\\'
            opened = pathlib.Path('opened-uri.txt')
            for view in ('chat', 'transcript'):
                paint_start = len(output) if view == 'transcript' else 0
                before = chat if view == 'chat' else open_transcript()
                assert (link in output[paint_start:]) == file_osc8
                row = next(row for row, line in before.items() if b'viewer file.txt' in line)
                column = len(before[row].decode().split('viewer file.txt')[0]) + 1
                offset = len(output)
                send(b'\x1b[<0;%d;%dM\x1b[<0;%d;%dm' % (column, row, column, row))
                wait_for(lambda _: opened.exists(), offset)
                assert opened.read_text().strip() == uri
                opened.unlink()
                assert viewport_rows().get(row) == before[row]
                assert not screen_switch.search(output[offset:])
            close_transcript(b'q')
        elif scenario == 'mouse':
            offset = len(output)
            release_provider.set()
            wait_view(lambda rows: contains(rows, b'viewer-first-reply'), offset)
            chat = update(b'viewer-draft', lambda rows: contains(rows, b'viewer-draft'))
            header, hidden = b'viewer-first-prompt', b'last-hidden-row'
            assert contains(chat, header) and not contains(chat, hidden), chat
            click_row(header, lambda rows: contains(rows, hidden) and contains(rows, b'viewer-draft'))
            drag_and_check(hidden)
            click_row(hidden, lambda rows: not contains(rows, hidden))
            click_row(header, lambda rows: contains(rows, hidden))
            transcript = open_transcript()
            assert contains(transcript, header) and not contains(transcript, hidden), transcript
            click_row(header, lambda rows: contains(rows, transcript_bar) and contains(rows, hidden))
            drag_and_check(header)
            chat = close_transcript(b'q')
            assert contains(chat, header) and contains(chat, hidden), chat
            transcript = open_transcript()
            assert contains(transcript, header) and not contains(transcript, hidden), transcript
        else:
            offset = len(output)
            release_provider.set()
            wait_view(lambda rows: contains(rows, b'viewer-first-reply'), offset)
            offset = len(output)
            submit(b'viewer-second-prompt')
            wait_view(lambda rows: contains(rows, b'viewer-tail'), offset)
            update(b'viewer-draft', lambda rows: contains(rows, b'viewer-draft'))
            view = open_transcript()
            assert contains(view, b'viewer-tail') and not contains(view, b'viewer-first-prompt'), view
            if scenario == 'browse':
                update(b'{', lambda rows: b'viewer-second-prompt' in rows.get(1, b''))
                first = update(b'{', lambda rows: b'viewer-first-prompt' in rows.get(1, b''))
                assert not contains(first, b'last-hidden-row'), first
                update(b'j', lambda rows: rows.get(1) == first[2] and rows.get(2) == first[3])
                update(b'k', lambda rows: rows == first)
                update(b'}', lambda rows: b'viewer-second-prompt' in rows.get(1, b''))
                update(b'g', lambda rows: contains(rows, b'viewer-first-prompt') and not contains(rows, b'viewer-tail'))
                update(b'G', lambda rows: contains(rows, b'viewer-tail'))
                close_transcript(ctrl_o)
                open_transcript()
                close_transcript(b'q')
                open_transcript()
                close_transcript(b'\x1b')
            elif scenario == 'scrollback':
                offset = len(output)
                send(b'[')
                exported = wait_for(lambda data: leave_alt in data and b'viewer-tail' in data, offset)
                assert screen_switch.findall(exported) == [leave_alt], exported
                native = exported.split(leave_alt, 1)[1]
                assert b'\x1b[2J' not in native and b'\x1b[3J' not in native, native
                assert_expanded(csi.sub(b'', native))
                close_transcript(b'q', switches=(enter_alt,))
            else:
                pinned = update(b'g', lambda rows: contains(rows, b'viewer-first-prompt')
                                and not contains(rows, b'viewer-tail'))
                assert not contains(pinned, b'last-hidden-row'), pinned
                offset = len(output)
                send(b'v')
                edited = wait_for(lambda data: enter_alt in data and end in data.split(enter_alt, 1)[1]
                                  and viewport_rows() == pinned, offset)
                assert screen_switch.findall(edited) == [leave_alt, enter_alt], edited
                assert edited.index(leave_alt) < edited.index(b'viewer-editor-ran') < edited.index(enter_alt), edited
                assert_expanded(pathlib.Path('editor-capture.txt').read_bytes())
                close_transcript(b'q')
            update(b'x', lambda rows: contains(rows, b'viewer-draftx'))
finally:
    try:
        os.kill(pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    os.waitpid(pid, 0)
    os.close(terminal)
"#;
