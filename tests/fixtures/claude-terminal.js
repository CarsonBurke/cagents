#!/usr/bin/env node
// Offline interactive Claude Code for terminal panes.
//
// The synthetic provider (chat-composer-claude.sh) speaks stream-json for
// native chat. A terminal pane instead runs Claude Code's interactive CLI, and
// that script hands such a launch to this file under node, as an npm
// installation runs `node .../claude`, so cagents recognizes and observes it
// as Claude. It never contacts a model.
//
// Like Claude Code, it publishes the conversation it holds in
// CONFIG/sessions/PID.json, keyed by its start time, and keeps each
// conversation's transcript in CONFIG/projects/PROJECT/ID.jsonl:
//
//   claude --resume ID  resumes that saved conversation, replaying its last two
//                       prompts with their tool calls, or exits 1 if none
//   claude --resume     shows the saved conversations to pick from
//   /clear              switches to a new conversation, which has no
//                       transcript until its first message
//   /exit, Ctrl+D       exits and removes the process record
//
// Any other line is a prompt: it and an invented reply join the current
// conversation's transcript.
//
//   claude agents --json  lists the live records in CONFIG/sessions with each
//                         one's status, as Claude Code's census does; cagents
//                         reads a terminal's working or waiting state from it
//   claude PROMPT         starts on PROMPT. When CONFIG/fixture-terminal-turns.json
//                         holds a turn for it, the pane shows that turn's tool
//                         calls and stays working until the process ends, or
//                         waits at its permission prompt until it is answered;
//                         see docs/chat-composer-fixture.md
'use strict';

const { spawnSync } = require('child_process');
const crypto = require('crypto');
const fs = require('fs');
const path = require('path');
const readline = require('readline');

const os = require('os');

// Native evidence installs the companion beside this executable. In the
// checkout it is in lib/, alongside the shell guard.
const guard = __filename.endsWith('.js') ? './lib/fixture-home.js' : './fixture-home.js';
const { requireFixtureHome } = require(guard);
const config = requireFixtureHome('CLAUDE_CONFIG_DIR');
// Never write into the account's real Claude home, whatever HOME says.
const realpath = (file) => {
    try {
        return fs.realpathSync(file);
    } catch {
        return path.resolve(file);
    }
};
if (realpath(config) === realpath(path.join(os.userInfo().homedir, '.claude'))) {
    process.stderr.write("claude-terminal fixture: refusing the account's real Claude home\n");
    process.exit(1);
}
// Claude Code's census of its running sessions: one row per live record,
// with the status cagents shows for the terminal holding it.
if (process.argv[2] === 'agents' && process.argv.includes('--json')) {
    const directory = path.join(config, 'sessions');
    let names = [];
    try {
        names = fs.readdirSync(directory).filter((name) => /^\d+\.json$/.test(name));
    } catch {
        // No sessions yet.
    }
    const rows = [];
    for (const name of names) {
        let record;
        try {
            record = JSON.parse(fs.readFileSync(path.join(directory, name), 'utf8'));
            process.kill(record.pid, 0);
        } catch {
            continue;
        }
        rows.push({
            pid: record.pid,
            sessionId: record.sessionId,
            cwd: record.cwd,
            kind: 'interactive',
            status: record.status || 'idle',
            // Like Claude Code, list the name but omit its source.
            name: record.name,
            startedAt: record.startedAt,
        });
    }
    process.stdout.write(`${JSON.stringify(rows)}\n`);
    process.exit(0);
}

const cwd = fs.realpathSync(process.cwd());
const projectDirectory = requireFixtureHome('CLAUDE_CONFIG_DIR',
    path.join(config, 'projects', cwd.replace(/[^a-zA-Z0-9]/g, '-')));
const recordPath = requireFixtureHome('CLAUDE_CONFIG_DIR', path.join(config, 'sessions', `${process.pid}.json`));

let resumed = null;
let picker = false;
let session = null;
// The prompt Claude Code starts on: its last argument, unless that is a flag's value.
let initial = null;
const VALUED = new Set(['--resume', '-r', '--session-id', '--model', '--permission-mode', '--settings',
    '--add-dir', '--append-system-prompt', '--mcp-config', '--allowedTools', '--disallowedTools', '--plugin-dir']);
const argv = process.argv.slice(2);
for (let index = 0; index < argv.length; index += 1) {
    const argument = argv[index];
    if (argument === '--resume' || argument === '-r') {
        // As in Claude Code, the conversation is optional.
        const next = argv[index + 1];
        if (next !== undefined && !next.startsWith('-')) {
            resumed = next;
            index += 1;
        } else {
            picker = true;
        }
    } else if (argument.startsWith('--resume=')) {
        resumed = argument.slice('--resume='.length);
    } else if (argument === '--session-id') {
        session = argv[index + 1];
        index += 1;
    } else if (argument.startsWith('--session-id=')) {
        session = argument.slice('--session-id='.length);
    } else if (argument === '--') {
        initial = argv.slice(index + 1).join(' ') || null;
        break;
    } else if (index === argv.length - 1 && !argument.startsWith('-') && !VALUED.has(argv[index - 1])) {
        initial = argument;
    }
}

const mailboxPlugin = fs.existsSync(path.join(config, 'fixture-terminal-mailbox'))
    ? argv.find((argument) => argument.startsWith('--plugin-dir=') &&
        path.basename(argument).startsWith('cagents-terminal-messages-'))
    : null;

function mailboxHook(event, fields = {}) {
    if (!mailboxPlugin) return '';
    const hooksPath = requireFixtureHome('terminal mailbox plugin',
        path.join(mailboxPlugin.slice('--plugin-dir='.length), 'hooks', 'hooks.json'));
    const config = JSON.parse(fs.readFileSync(hooksPath, 'utf8'));
    const answers = [];
    for (const group of config.hooks[event] || []) {
        for (const hook of group.hooks) {
            const result = spawnSync('/bin/sh', ['-c', hook.command], {
                input: JSON.stringify({ hook_event_name: event, session_id: session, cwd, ...fields }),
                encoding: 'utf8',
                timeout: hook.timeout * 1000,
            });
            if (result.status !== 0) throw new Error(`Fixture hook ${event} failed`);
            if (result.stdout.trim()) {
                const answer = JSON.parse(result.stdout);
                answers.push(answer.hookSpecificOutput?.additionalContext || answer.reason);
            }
        }
    }
    return answers.filter(Boolean).join('\n\n');
}


const out = (text) => process.stdout.write(text.replace(/\n/g, '\r\n'));
const dim = (text) => `\x1b[2m${text}\x1b[22m`;
const bold = (text) => `\x1b[1m${text}\x1b[22m`;
const accent = (text) => `\x1b[38;5;173m${text}\x1b[39m`;
const columns = () => Math.max(40, process.stdout.columns || 80);
const clip = (text, width) => (text.length > width ? `${text.slice(0, width - 1)}…` : text);

// Wraps text at word boundaries to WIDTH columns, at most LIMIT lines, the
// last ending in an ellipsis when text remains.
function wrap(text, width, limit) {
    const lines = [];
    let current = '';
    for (const word of text.split(/\s+/).filter(Boolean)) {
        const candidate = current ? `${current} ${word}` : word;
        if (candidate.length <= width) {
            current = candidate;
            continue;
        }
        if (current) lines.push(current);
        current = clip(word, width);
    }
    if (current) lines.push(current);
    if (lines.length <= limit) return lines;
    const kept = lines.slice(0, limit);
    // Make room for the ellipsis by dropping whole words where possible.
    let last = kept[limit - 1];
    while (last.length > width - 1 && last.includes(' ')) last = last.slice(0, last.lastIndexOf(' '));
    kept[limit - 1] = `${last.slice(0, width - 1)}…`;
    return kept;
}

// The working directory as the banner shows it. Inside a fixture, a path
// under the fixture's own HOME is shown from ~, and any other from the
// fixture's root standing in for ~, so a capture reads like
// ~/projects/acme-api wherever the profile puts its projects. Outside one, a
// path under HOME is shown from ~, and any other path by its last component,
// so the host's home never appears.
function shownDirectory(directory) {
    const within = (root) => directory === root || directory.startsWith(`${root}${path.sep}`);
    const relative = (root) => {
        const inside = path.relative(root, directory);
        return inside ? `~/${inside}` : '~';
    };
    const home = process.env.HOME;
    for (let current = directory; ; current = path.dirname(current)) {
        try {
            if (fs.lstatSync(path.join(current, '.cagents-fixture-root')).isFile()) {
                return relative(home && within(home) && home.startsWith(`${current}${path.sep}`) ? home : current);
            }
        } catch {
            // No marker at this level.
        }
        if (path.dirname(current) === current) break;
    }
    if (home && within(home)) return relative(home);
    return path.basename(directory) || directory;
}

function transcriptPath(id) {
    return requireFixtureHome('CLAUDE_CONFIG_DIR', path.join(projectDirectory, `${id}.jsonl`));
}

function readTranscript(file) {
    let lines;
    try {
        lines = fs.readFileSync(file, 'utf8').split('\n');
    } catch {
        return null;
    }
    const messages = [];
    for (const line of lines) {
        let record;
        try {
            record = JSON.parse(line);
        } catch {
            continue;
        }
        if ((record.type !== 'user' && record.type !== 'assistant') || !record.message) {
            continue;
        }
        const content = record.message.content;
        const text = typeof content === 'string'
            ? content
            : Array.isArray(content)
                ? content.filter((part) => part.type === 'text').map((part) => part.text).join(' ')
                : '';
        if (text) {
            messages.push({ role: record.type, text: text.replace(/\s+/g, ' ').trim(), record });
        }
    }
    return messages;
}

// The kernel's start time, in clock ticks after boot, tells this process's
// record from one a later process with the same PID writes.
function processStart() {
    const stat = fs.readFileSync('/proc/self/stat', 'utf8');
    return stat.slice(stat.lastIndexOf(')') + 2).split(' ')[19];
}

// What the census reports: idle at the prompt, busy during a scripted turn,
// waiting at its permission prompt.
let status = 'idle';
function publish() {
    fs.mkdirSync(path.dirname(recordPath), { recursive: true, mode: 0o700 });
    const temporary = `${recordPath}.${crypto.randomUUID()}.tmp`;
    fs.writeFileSync(temporary, `${JSON.stringify({
        pid: process.pid,
        sessionId: session,
        cwd,
        name: `${path.basename(cwd)}-98`,
        nameSource: 'derived',
        startedAt: started,
        procStart: processStart(),
        kind: 'interactive',
        entrypoint: 'cli',
        status,
    })}\n`, { mode: 0o600 });
    fs.renameSync(temporary, recordPath);
}

function withdraw() {
    try {
        const record = JSON.parse(fs.readFileSync(recordPath, 'utf8'));
        if (record.pid === process.pid && record.procStart === processStart()) {
            fs.unlinkSync(recordPath);
        }
    } catch {
        // Nothing of ours to remove.
    }
}

function exit(status) {
    withdraw();
    if (process.stdin.isTTY) {
        process.stdin.setRawMode(false);
    }
    out('\x1b[?2004l\n');
    process.exit(status);
}

function banner() {
    out(`${accent('✻')} ${bold('Claude Code')}\n`);
    out(`${dim(`  ${shownDirectory(cwd)}`)}\n\n`);
}

// What Claude Code's transcript view names each tool, and the argument it
// shows beside the name.
const TOOL_NAMES = { Grep: 'Search', Edit: 'Update', MultiEdit: 'Update' };
function toolCall(use) {
    const input = use.input || {};
    const shown = (file) => (path.isAbsolute(file) ? path.relative(cwd, file) || file : file);
    const argument = input.command
        ?? (input.file_path && shown(input.file_path))
        ?? (input.pattern && `pattern: "${input.pattern}"${input.path ? `, path: "${shown(input.path)}"` : ''}`)
        ?? input.description
        ?? '';
    return `${TOOL_NAMES[use.name] || use.name}(${argument})`;
}

// A tool result as the transcript view summarizes it: a command's first few
// lines of output, and one line for anything else.
function toolResult(use, result) {
    const text = typeof result === 'string'
        ? result
        : Array.isArray(result) ? result.filter((part) => part.type === 'text').map((part) => part.text).join('\n') : '';
    const lines = text.split('\n').filter((line) => line.trim());
    const count = (number, noun) => `${number} ${noun}${number === 1 ? '' : /(?:s|ch|sh|x)$/.test(noun) ? 'es' : 's'}`;
    if (use.name === 'Read') return [`Read ${count(lines.length, 'line')}`];
    if (use.name === 'Edit' && typeof use.input?.new_string === 'string') {
        const added = use.input.new_string.split('\n').length;
        const removed = (use.input.old_string || '').split('\n').length;
        const file = path.isAbsolute(use.input.file_path) ? path.relative(cwd, use.input.file_path) : use.input.file_path;
        return [`Updated ${file} with ${count(added, 'addition')} and ${count(removed, 'removal')}`];
    }
    if (use.name === 'Grep') return [`Found ${count(lines.length, 'match')}`];
    const kept = lines.slice(0, use.name === 'Bash' ? 3 : 1);
    if (lines.length > kept.length) kept.push(`… +${lines.length - kept.length} lines`);
    return kept;
}

// The conversation as Claude Code replays it on resume: prompts, replies with
// their code blocks, and each tool call with its result, from the last two
// prompts on.
function history(file) {
    let lines;
    try {
        lines = fs.readFileSync(file, 'utf8').split('\n');
    } catch {
        return [];
    }
    const entries = [];
    const results = new Map();
    for (const line of lines) {
        let record;
        try {
            record = JSON.parse(line);
        } catch {
            continue;
        }
        const content = record.message && record.message.content;
        if (record.type === 'user' && typeof content === 'string') {
            if (!content.trimStart().startsWith('<')) entries.push({ kind: 'prompt', text: content });
        } else if (Array.isArray(content)) {
            for (const part of content) {
                if (part.type === 'tool_result') results.set(part.tool_use_id, part.content);
                else if (record.type === 'user' && part.type === 'text') entries.push({ kind: 'prompt', text: part.text });
                else if (record.type === 'assistant' && part.type === 'text') entries.push({ kind: 'reply', text: part.text });
                else if (record.type === 'assistant' && part.type === 'tool_use') entries.push({ kind: 'tool', use: part });
            }
        }
    }
    const prompts = entries.flatMap((entry, index) => (entry.kind === 'prompt' ? [index] : []));
    return entries.slice(prompts.length > 2 ? prompts[prompts.length - 2] : 0)
        .map((entry) => (entry.kind === 'tool' ? { ...entry, result: results.get(entry.use.id) } : entry));
}

// Prose wraps at word boundaries; a code block keeps its lines, clipped, and
// inline code loses its backticks, as Claude Code renders them.
function reply(text, width) {
    const lines = [];
    let code = false;
    for (const paragraph of text.split('\n')) {
        if (paragraph.startsWith('```')) {
            code = !code;
            continue;
        }
        if (code) lines.push(clip(paragraph, width));
        else if (paragraph.trim()) lines.push(...wrap(paragraph.replace(/`([^`\n]+)`/g, '$1'), width, Infinity));
        else lines.push('');
    }
    return lines;
}

function describe() {
    const file = transcriptPath(session);
    if (readTranscript(file) === null) {
        out(`${dim('New conversation')}\n\n`);
        return;
    }
    out(`${dim('Resumed conversation')}\n\n`);
    const width = columns() - 2;
    for (const entry of history(file)) {
        if (entry.kind === 'prompt') {
            const [first, ...rest] = wrap(entry.text, width, Infinity);
            out(`> ${first}\n${rest.map((line) => `  ${line}\n`).join('')}\n`);
        } else if (entry.kind === 'reply') {
            const [first, ...rest] = reply(entry.text, width);
            out(`${accent('●')} ${first}\n${rest.map((line) => (line ? `  ${line}\n` : '\n')).join('')}\n`);
        } else {
            out(`${green('●')} ${bold(clip(toolCall(entry.use), width))}\n`);
            const result = entry.result === undefined ? [] : toolResult(entry.use, entry.result);
            result.forEach((line, index) => out(`${index ? '     ' : '  ⎿  '}${dim(clip(line, width - 5))}\n`));
            out('\n');
        }
    }
}

let line = '';
function prompt() {
    out(`${dim('─'.repeat(columns()))}\n> `);
}

function append(record) {
    fs.mkdirSync(projectDirectory, { recursive: true, mode: 0o700 });
    const previous = readTranscript(transcriptPath(session));
    const parent = previous && previous.length ? previous[previous.length - 1].record.uuid : null;
    const full = {
        ...record,
        uuid: crypto.randomUUID(),
        parentUuid: parent,
        sessionId: session,
        cwd,
        timestamp: new Date().toISOString(),
    };
    fs.appendFileSync(transcriptPath(session), `${JSON.stringify(full)}\n`, { mode: 0o600 });
}

function submit(text) {
    if (text === '/exit' || text === '/quit') {
        exit(0);
    }
    if (text === '/clear') {
        session = crypto.randomUUID();
        publish();
        out('\x1b[2J\x1b[H');
        banner();
        out(`${dim('Cleared. New conversation')}\n\n`);
        prompt();
        return;
    }
    if (text && scriptedTurn(text)) {
        out('\x1b[2J\x1b[H');
        banner();
        startTurn(text);
        return;
    }
    if (text) {
        const context = mailboxHook('UserPromptSubmit');
        const reply = context ? `Fixture received session message:\n${context}` : `Fixture reply: ${text}`;
        append({ type: 'user', message: { role: 'user', content: text } });
        append({
            type: 'assistant',
            message: { role: 'assistant', model: 'fixture', content: [{ type: 'text', text: reply }] },
        });
        out(`\n${accent('●')} ${reply}\n\n`);
    } else {
        out('\n');
    }
    prompt();
}

// A scripted turn from CONFIG/fixture-terminal-turns.json, keyed by its
// prompt, or null. Each turn has the terminal `title` it sets and lists
// `steps`, then either `permission` (the command it stops to ask about) or
// `spinner` and `elapsed` (what it is busy with); see
// docs/chat-composer-fixture.md.
function scriptedTurn(text) {
    try {
        const turns = JSON.parse(fs.readFileSync(path.join(config, 'fixture-terminal-turns.json'), 'utf8'));
        return Object.prototype.hasOwnProperty.call(turns, text) ? turns[text] : null;
    } catch {
        return null;
    }
}

const green = (text) => `\x1b[32m${text}\x1b[39m`;
const red = (text) => `\x1b[31m${text}\x1b[39m`;

// Draws a turn as Claude Code does: the prompt, each tool call with its
// result beneath, the assistant's prose, and then either the busy spinner and
// input box or the permission prompt. Static, so successive frames match.
function drawTurn(text, turn) {
    const width = columns() - 2;
    const [first, ...rest] = wrap(text, width, 4);
    out(`> ${first}\n${rest.map((line) => `  ${line}\n`).join('')}\n`);
    for (const step of turn.steps || []) {
        if (step.text) {
            const [head, ...tail] = wrap(step.text, width, 8);
            out(`● ${head}\n${tail.map((line) => `  ${line}\n`).join('')}\n`);
            continue;
        }
        out(`${green('●')} ${bold(step.tool)}(${clip(step.args, width - step.tool.length - 4)})\n`);
        const result = Array.isArray(step.result) ? step.result : [step.result];
        result.forEach((line, index) => {
            const lead = index === 0 ? '  ⎿  ' : '     ';
            const shown = clip(line, width - 5);
            out(`${lead}${shown.startsWith('+') ? green(shown) : shown.startsWith('-') ? red(shown) : dim(shown)}\n`);
        });
        out('\n');
    }
    if (turn.permission) {
        const inner = Math.min(width - 2, 76);
        const row = (content, plain = content) => `${accent('│')} ${content}${' '.repeat(Math.max(0, inner - 1 - plain.length))}${accent('│')}\n`;
        out(`${accent(`╭${'─'.repeat(inner)}╮`)}\n`);
        out(row(bold(turn.permission.title), turn.permission.title));
        out(row(''));
        for (const line of [turn.permission.command, turn.permission.description]) {
            const shown = clip(line, inner - 5);
            out(row(`  ${shown}`, `  ${shown}`));
        }
        out(row(''));
        out(row('Do you want to proceed?'));
        permissionOptions(turn).forEach((option, index) => {
            const shown = clip(`${index + 1}. ${option}`, inner - 5);
            out(row(`${index === pointed ? accent('❯') : ' '} ${index === pointed ? accent(shown) : shown}`, `  ${shown}`));
        });
        out(`${accent(`╰${'─'.repeat(inner)}╯`)}\n`);
        return;
    }
    if (!turn.spinner) {
        prompt();
        return;
    }
    // The status drops its hint before it would wrap, as Claude Code's does.
    const status = [`${turn.elapsed} · esc to interrupt`, turn.elapsed]
        .find((detail) => turn.spinner.length + detail.length + 5 <= width) || turn.elapsed;
    out(`${accent('✻')} ${accent(turn.spinner)} ${dim(`(${status})`)}\n\n`);
    prompt();
}

const permissionOptions = (turn) => ['Yes', `Yes, and don't ask again for ${turn.permission.always}`,
    'No, and tell Claude what to do differently (esc)'];

function redrawTurn() {
    out('\x1b[2J\x1b[H');
    banner();
    drawTurn(activeTurn.text, activeTurn.turn);
}

// Ends a turn at its permission prompt as answering it does: the command
// runs or is refused, and Claude Code is back at its input box.
function answerPermission(option) {
    const { text, turn } = activeTurn;
    const allowed = option < 2;
    const { command, result, reply: said } = turn.permission;
    const steps = [...(turn.steps || []), { tool: 'Bash', args: command,
        result: allowed ? result || '(No output)' : 'Interrupted · What should Claude do instead?' }];
    if (allowed) {
        steps.push({ text: said || 'Done.' });
        append({
            type: 'assistant',
            message: { role: 'assistant', model: 'fixture', content: [{ type: 'text', text: said || 'Done.' }] },
        });
    }
    activeTurn.turn = { title: turn.title, steps };
    redrawTurn();
    activeTurn = null;
    status = 'idle';
    publish();
}

// Which answer the permission prompt points at.
let pointed = 0;
let activeTurn = null;
// Starts the scripted turn for TEXT, if there is one: busy at once, or idle
// and then waiting, so cagents sees the wait arrive as it would a real one.
function startTurn(text) {
    const turn = scriptedTurn(text);
    if (!turn) return false;
    append({ type: 'user', message: { role: 'user', content: text } });
    activeTurn = { text, turn };
    // Claude Code names the terminal after the task it is working on, and
    // leads the name with its activity: 2.1.325 alternates "◐" and "◑"
    // every 960 ms while it works, and shows "✳" otherwise.
    if (turn.title) out(`\x1b]0;✳ ${turn.title}\x07`);
    drawTurn(text, turn);
    if (turn.title && !turn.permission) {
        let frame = 0;
        setInterval(() => {
            out(`\x1b]0;${frame++ % 2 ? '◑' : '◐'} ${turn.title}\x07`);
        }, 960).unref();
    }
    if (turn.permission) {
        pointed = 0;
        const asked = activeTurn;
        setTimeout(() => {
            if (activeTurn !== asked) return;
            status = 'waiting';
            publish();
        }, 3000);
    } else {
        status = 'busy';
        publish();
    }
    return true;
}

function conversations() {
    let entries;
    try {
        entries = fs.readdirSync(projectDirectory);
    } catch {
        return [];
    }
    return entries
        .filter((name) => /^[0-9a-f-]{36}\.jsonl$/.test(name))
        .map((name) => {
            const file = path.join(projectDirectory, name);
            const messages = readTranscript(file) || [];
            const first = messages.find((message) => message.role === 'user');
            return {
                id: name.slice(0, 36),
                title: first ? first.text : '(no prompt)',
                count: messages.length,
                modified: fs.statSync(file).mtimeMs,
            };
        })
        .filter((entry) => entry.count > 0)
        .sort((left, right) => right.modified - left.modified);
}

let choices = [];
let selected = 0;
function drawPicker() {
    out('\x1b[2J\x1b[H');
    banner();
    out(`${bold('Resume a conversation')}\n\n`);
    if (choices.length === 0) {
        out(`${dim('No saved conversations in this folder.')}\n`);
    }
    const width = columns() - 6;
    choices.forEach((choice, index) => {
        const pointer = index === selected ? accent('❯') : ' ';
        const title = index === selected ? bold(clip(choice.title, width)) : clip(choice.title, width);
        out(`${pointer} ${title}\n`);
        out(`  ${dim(`${choice.count} messages`)}\n\n`);
    });
    out(dim('↑/↓ to select · Enter to resume · Esc to start a new conversation'));
}

function choose(id) {
    picker = false;
    out('\x1b[2J\x1b[H');
    session = id || crypto.randomUUID();
    publish();
    banner();
    describe();
    prompt();
}

const started = Date.now();
if (!process.stdin.isTTY || !process.stdout.isTTY) {
    process.stderr.write('claude-terminal fixture: needs a terminal\n');
    process.exit(2);
}
if (resumed !== null) {
    if (readTranscript(transcriptPath(resumed)) === null) {
        process.stderr.write(`No conversation found with session ID: ${resumed}\n`);
        process.exit(1);
    }
    session = resumed;
} else if (session === null) {
    session = crypto.randomUUID();
}
for (const signal of ['SIGHUP', 'SIGTERM']) {
    process.on(signal, () => exit(129));
}
readline.emitKeypressEvents(process.stdin);
process.stdin.setRawMode(true);
// Pastes come marked, so one of several lines stays one prompt.
out('\x1b[?2004h');
let pasting = false;
process.stdin.on('keypress', (sequence, key = {}) => {
    if (key.ctrl && (key.name === 'c' || key.name === 'd')) {
        exit(0);
    }
    if (activeTurn) {
        const { turn } = activeTurn;
        if (!turn.permission) return;
        const options = permissionOptions(turn).length;
        if (key.name === 'up' || key.name === 'down') {
            pointed = Math.max(0, Math.min(options - 1, pointed + (key.name === 'up' ? -1 : 1)));
            redrawTurn();
        } else if (key.name === 'return') {
            answerPermission(pointed);
        } else if (key.name === 'escape') {
            answerPermission(options - 1);
        } else if (sequence >= '1' && sequence <= String(options)) {
            answerPermission(Number(sequence) - 1);
        }
        return;
    }
    if (key.name === 'paste-start' || key.name === 'paste-end') {
        pasting = key.name === 'paste-start';
        return;
    }
    if (picker) {
        if (key.name === 'up') {
            selected = Math.max(0, selected - 1);
            drawPicker();
        } else if (key.name === 'down') {
            selected = Math.min(choices.length - 1, selected + 1);
            drawPicker();
        } else if (key.name === 'return') {
            choose(choices[selected] && choices[selected].id);
        } else if (key.name === 'escape') {
            choose(null);
        }
        return;
    }
    if (pasting && (key.name === 'return' || key.name === 'enter')) {
        line += '\n';
        out('\n  ');
    } else if (key.name === 'return' || key.name === 'enter') {
        const text = line.trim();
        line = '';
        submit(text);
    } else if (key.name === 'backspace') {
        if (line) {
            line = line.slice(0, -1);
            out('\b \b');
        }
    } else if (sequence && sequence.length === 1 && sequence >= ' ') {
        line += sequence;
        out(sequence);
    }
});
// Lines are drawn for the terminal's width, so a resize, such as the pane
// settling after launch, redraws them, unless the user has started typing.
process.stdout.on('resize', () => {
    if (picker) {
        drawPicker();
    } else if (activeTurn) {
        redrawTurn();
    } else if (!line) {
        // Scrollback drawn for the old width goes too, as Claude Code clears it.
        out('\x1b[2J\x1b[3J\x1b[H');
        banner();
        describe();
        prompt();
    }
});

if (picker) {
    // The picker holds no conversation, so it publishes no record until one
    // is chosen, as Claude Code's does.
    choices = conversations();
    drawPicker();
} else {
    publish();
    mailboxHook('SessionStart');
    banner();
    if (!(initial && startTurn(initial))) {
        describe();
        prompt();
        if (initial) {
            out(initial);
            submit(initial);
        }
    }
}
