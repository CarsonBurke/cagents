#!/usr/bin/env node
// Offline interactive Codex for terminal panes.
//
// The fixture's `codex` (fixture-codex.sh) runs an app-server peer for native
// chat. A terminal pane instead runs Codex's interactive CLI, and that script
// hands such a launch to this file under node, as an npm installation runs
// `node .../codex`, so cagents recognizes and observes it as Codex. It never
// contacts a model.
//
//   codex [PROMPT]  starts on PROMPT. When CODEX_HOME/fixture-terminal-turns.json
//                   holds a turn for it, the pane shows that turn's steps and
//                   stays working until the process ends: like Codex, it holds
//                   its rollout under CODEX_HOME/sessions open for writing,
//                   with the turn started and not finished, which is what
//                   cagents reads a Codex terminal's activity from. Any other
//                   prompt, or a line typed at the prompt, gets an invented
//                   reply and finishes its turn, which the app-server peer that
//                   next resumes the conversation shows. See docs/fixtures.md.
//   codex resume ID
//                   shows the saved native fixture turn for ID when its
//                   app-server peer wrote one beside the rollout.
'use strict';

const crypto = require('crypto');
const fs = require('fs');
const path = require('path');
const readline = require('readline');

// Native evidence installs the companion beside this executable. In the
// checkout it is in lib/, alongside the shell guard.
const guard = __filename.endsWith('.js') ? './lib/fixture-home.js' : './fixture-home.js';
const { requireFixtureHome } = require(guard);
const home = requireFixtureHome('CODEX_HOME');

const out = (text) => process.stdout.write(text.replace(/\n/g, '\r\n'));
const dim = (text) => `\x1b[2m${text}\x1b[22m`;
const bold = (text) => `\x1b[1m${text}\x1b[22m`;
const cyan = (text) => `\x1b[36m${text}\x1b[39m`;
const green = (text) => `\x1b[32m${text}\x1b[39m`;
const red = (text) => `\x1b[31m${text}\x1b[39m`;
const columns = () => Math.max(40, process.stdout.columns || 80);
const clip = (text, width) => (text.length > width ? `${text.slice(0, width - 1)}…` : text);

// The prompt Codex starts on: its last argument, unless that is a flag's value.
const VALUED = new Set(['-m', '--model', '-c', '--config', '-C', '--cd', '-s', '--sandbox',
    '-a', '--ask-for-approval', '-p', '--profile', '-i', '--image', '--remote']);
const argv = process.argv.slice(2);
const resumedId = argv[0] === 'resume' && /^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/i.test(argv[1])
    ? argv[1] : null;
let initial = null;
const last = argv[argv.length - 1];
if (!resumedId && last !== undefined && !last.startsWith('-') && !VALUED.has(argv[argv.length - 2])) {
    initial = last;
}

const cwd = fs.realpathSync(process.cwd());

function savedTurn() {
    const sessions = path.join(home, 'sessions');
    if (!resumedId || !fs.existsSync(sessions)) return null;
    const file = fs.readdirSync(sessions, { recursive: true })
        .find((entry) => path.basename(entry) === `turn-${resumedId}.json`);
    if (!file) return null;
    const filename = requireFixtureHome('CODEX_HOME', path.join(sessions, file));
    const state = JSON.parse(fs.readFileSync(filename, 'utf8'));
    return state.thread === resumedId ? state.latest : null;
}

const resumedTurn = savedTurn();

// The working directory as the header shows it: from ~ inside the fixture's
// HOME, else by its last component, so the host's home never appears.
function shownDirectory(directory) {
    const base = process.env.HOME;
    if (base && (directory === base || directory.startsWith(`${base}${path.sep}`))) {
        const inside = path.relative(base, directory);
        return inside ? `~/${inside}` : '~';
    }
    return path.basename(directory) || directory;
}

function model() {
    try {
        const models = JSON.parse(fs.readFileSync(path.join(home, 'fixture-models.json'), 'utf8')).data;
        return (models.find((entry) => entry.isDefault) || models[0]).model;
    } catch {
        return 'gpt-5-codex';
    }
}

function wrap(text, width) {
    const lines = [];
    let current = '';
    for (const word of text.split(/\s+/).filter(Boolean)) {
        const candidate = current ? `${current} ${word}` : word;
        if (candidate.length <= width) {
            current = candidate;
        } else {
            if (current) lines.push(current);
            current = clip(word, width);
        }
    }
    if (current) lines.push(current);
    return lines;
}

// The rollout Codex writes for this conversation. Its descriptor stays open
// for writing for as long as the process runs, as Codex's does.
const id = crypto.randomUUID();
const now = new Date();
const stamp = now.toISOString().replace(/\.\d+Z$/, '').replace(/:/g, '-');
const day = now.toISOString().slice(0, 10).split('-');
const rolloutPath = requireFixtureHome('CODEX_HOME',
    path.join(home, 'sessions', ...day, `rollout-${stamp}-${id}.jsonl`));
let rollout = null;
function record(type, payload) {
    if (rollout === null) {
        fs.mkdirSync(path.dirname(rolloutPath), { recursive: true, mode: 0o700 });
        rollout = fs.openSync(rolloutPath, 'a', 0o600);
        record('session_meta', {
            id, timestamp: now.toISOString(), cwd, originator: 'codex_cli_rs', source: 'cli',
        });
    }
    fs.writeSync(rollout, `${JSON.stringify({ timestamp: new Date().toISOString(), type, payload })}\n`);
}

function scriptedTurn(text) {
    try {
        const turns = JSON.parse(fs.readFileSync(path.join(home, 'fixture-terminal-turns.json'), 'utf8'));
        return Object.prototype.hasOwnProperty.call(turns, text) ? turns[text] : null;
    } catch {
        return null;
    }
}

function header() {
    const inner = Math.min(columns() - 2, 60);
    const row = (content, plain = content) => `${dim('│')} ${content}${' '.repeat(Math.max(0, inner - 1 - plain.length))}${dim('│')}\n`;
    const directory = clip(shownDirectory(cwd), inner - 13);
    out(`${dim(`╭${'─'.repeat(inner)}╮`)}\n`);
    out(row(`${dim('>_')} ${bold('OpenAI Codex')}`, '>_ OpenAI Codex'));
    out(row(''));
    out(row(`${dim('model:')}     ${model()}`, `model:     ${model()}`));
    out(row(`${dim('directory:')} ${directory}`, `directory: ${directory}`));
    out(`${dim(`╰${'─'.repeat(inner)}╯`)}\n\n`);
}

function composer() {
    out(`\n${bold('›')} `);
}

function footer() {
    // Saves the cursor, writes the hint on the line below, and returns.
    out(`\x1b7\n\n  ${dim('? for shortcuts')}\x1b8`);
}

function echoPrompt(text) {
    const width = columns() - 2;
    const [first, ...rest] = wrap(text, width);
    out(`${bold('›')} ${first}\n${rest.map((line) => `  ${line}\n`).join('')}\n`);
}

function drawResumedTurn() {
    if (!resumedTurn) return;
    out(`Resumed conversation ${resumedId}\n`);
    for (const item of resumedTurn.items) {
        if (item.type === 'userMessage') {
            const text = item.content.filter((part) => part.type === 'text').map((part) => part.text).join('\n');
            echoPrompt(text);
        } else if (item.type === 'agentMessage') {
            out(`${dim('•')} ${item.text}\n`);
        }
    }
}

// Draws a scripted turn as Codex does: each step's title and its lines, then
// the working status. Static, so successive frames match.
function drawTurn(text, turn) {
    const width = columns() - 4;
    echoPrompt(text);
    for (const step of turn.steps || []) {
        if (step.text) {
            const [head, ...tail] = wrap(step.text, width);
            out(`${dim('•')} ${head}\n${tail.map((line) => `  ${line}\n`).join('')}\n`);
            continue;
        }
        out(`${dim('•')} ${bold(step.title)}\n`);
        (step.lines || []).forEach((line, index) => {
            const lead = index === 0 ? `  ${dim('└')} ` : '    ';
            const shown = clip(line, width - 4);
            out(`${lead}${shown.startsWith('+') ? green(shown) : shown.startsWith('-') ? red(shown) : shown}\n`);
        });
        out('\n');
    }
    const status = [`${turn.elapsed} • esc to interrupt`, turn.elapsed]
        .find((detail) => detail.length + 12 <= width) || turn.elapsed;
    out(`${cyan('◦')} ${bold('Working')} ${dim(`(${status})`)}\n`);
    composer();
    footer();
}

let activeTurn = null;
function startTurn(text) {
    const turn = scriptedTurn(text);
    if (!turn) return false;
    activeTurn = { text, turn };
    if (turn.title) out(`\x1b]0;${turn.title}\x07`);
    record('event_msg', { type: 'user_message', message: text });
    record('event_msg', { type: 'task_started', started_at: Math.floor(Date.now() / 1000) });
    drawTurn(text, turn);
    return true;
}

// Keeps the finished turns beside the rollout, as codex-tool-rows.py does, for
// the app-server peer that next resumes this conversation.
const finished = [];
function saveTurn(text, answer) {
    const turn = crypto.randomUUID();
    const at = Math.floor(Date.now() / 1000);
    finished.push({
        id: turn, status: 'completed', error: null, startedAt: at, completedAt: at, durationMs: 0,
        items: [
            { id: `${turn}-user`, type: 'userMessage', content: [{ type: 'text', text }] },
            { id: `${turn}-answer`, type: 'agentMessage', text: answer },
        ],
    });
    fs.writeFileSync(path.join(path.dirname(rolloutPath), `turn-${id}.json`), JSON.stringify({
        thread: id, child: crypto.randomUUID(), latest: finished.at(-1), earlier: finished.slice(0, -1),
    }), { mode: 0o600 });
}

function reply(text) {
    record('event_msg', { type: 'task_started', started_at: Math.floor(Date.now() / 1000) });
    record('event_msg', { type: 'user_message', message: text });
    const answer = `Fixture reply: ${text}`;
    record('event_msg', { type: 'agent_message', message: answer });
    record('event_msg', { type: 'task_complete', last_agent_message: answer });
    saveTurn(text, answer);
    out(`\n\n${dim('•')} ${answer}\n`);
}

function redraw() {
    out('\x1b[2J\x1b[H');
    header();
    if (activeTurn) {
        drawTurn(activeTurn.text, activeTurn.turn);
    } else {
        drawResumedTurn();
        composer();
        footer();
    }
}

if (!process.stdin.isTTY || !process.stdout.isTTY) {
    process.stderr.write('codex-terminal fixture: needs a terminal\n');
    process.exit(2);
}
function exit(status) {
    if (rollout !== null) fs.closeSync(rollout);
    process.stdin.setRawMode(false);
    out('\n');
    process.exit(status);
}
for (const signal of ['SIGHUP', 'SIGTERM']) {
    process.on(signal, () => exit(129));
}
let line = '';
readline.emitKeypressEvents(process.stdin);
process.stdin.setRawMode(true);
process.stdin.on('keypress', (sequence, key = {}) => {
    if (key.ctrl && (key.name === 'c' || key.name === 'd')) {
        exit(0);
    }
    if (activeTurn) {
        return;
    }
    if (key.name === 'return' || key.name === 'enter') {
        const text = line.trim();
        line = '';
        if (text && scriptedTurn(text)) {
            out('\x1b[2J\x1b[H');
            header();
            startTurn(text);
        } else if (text) {
            reply(text);
            composer();
            footer();
        }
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
process.stdout.on('resize', () => {
    if (!line) redraw();
});

header();
drawResumedTurn();
if (!(initial && startTurn(initial))) {
    if (initial) {
        echoPrompt(initial);
        reply(initial);
    }
    composer();
    footer();
}
