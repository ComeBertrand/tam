/**
 * tam's extension for pi: what Claude's hooks are for a Claude agent.
 *
 * tam writes this file when it starts a pi agent and loads it with
 * `pi --extension <file>`; it is written again only when what it would hold
 * changed (the program it calls back into). Do not edit: tam owns it.
 *
 * Each event runs `tam hook-notify` with the payload shape of Claude's
 * hooks, which is what the daemon reads whatever the agent: the agent's
 * state and session, its task and peers, and the messages waiting for it.
 * What Claude has no hook for goes as events of pi's own (`Pi…`), which
 * only the daemon's pi provider reads. Outside tam there is no
 * `TAM_AGENT_ID` (the daemon that spawned the agent sets it), so the
 * extension does nothing.
 *
 * It also refuses pi's `edit` and `write` tools in the other members'
 * worktrees, which tam names in the `--tam-read-only` flag, as Claude's
 * settings deny edits there. pi's bash still writes anywhere.
 *
 * pi awaits most handlers: a report holds pi up until the daemon answers,
 * 5 s at most. Nothing here may throw into pi (a `tool_call` handler that
 * throws blocks the call), and nothing may call pi once its session is
 * torn down (`/new`, `/resume`, `/fork`, `/reload`, exit): a stale `pi`
 * throws, and a throw in a child process's callback ends pi.
 */
import { spawn } from "node:child_process";
import { readlinkSync, realpathSync } from "node:fs";
import { homedir } from "node:os";
import { basename, dirname, join, resolve, sep } from "node:path";
import { fileURLToPath } from "node:url";

/** The tam that started this agent: `hook-notify`, `inbox-wait`. */
const TAM = __TAM_PROGRAM__;
const AGENT = process.env.TAM_AGENT_ID || "";

/** The flag naming the directories the agent may read, not edit: a JSON
 * array (pi keeps one value per flag). */
const READ_ONLY_FLAG = "tam-read-only";

/** The tools that write files, given their `path`. */
const FILE_TOOLS = ["edit", "write"];

/** How long a report may take: as long as Claude gives its hooks. */
const REPORT_TIMEOUT_MS = 5000;

/** How many times a message handed over is given to pi at most. */
const MAX_SENDS = 2;

/**
 * Whether pi will ask on its terminal whether to trust `cwd`, as pi decides
 * once every extension left it undecided: no decision saved for the folder
 * or one above it, and `defaultProjectTrust` (pi's own settings only) is
 * `ask`. A decision taken earlier in this process is never asked about
 * again (pi does not tell extensions then). `false` when pi's API cannot
 * say: no question rather than a false one.
 */
async function asksTrust(cwd) {
	try {
		const { ProjectTrustStore, SettingsManager, getAgentDir } = await import(
			"@earendil-works/pi-coding-agent"
		);
		const agentDir = getAgentDir();
		if (new ProjectTrustStore(agentDir).get(cwd) !== null) return false;
		const settings = SettingsManager.create(cwd, agentDir, { projectTrusted: false });
		return settings.getDefaultProjectTrust() === "ask";
	} catch {
		return false;
	}
}

/** Run `tam` with `input` on stdin; its stdout, or "" (never rejects). */
function tam(args, input) {
	return new Promise((done) => {
		let out = "";
		let child;
		try {
			child = spawn(TAM, args, { stdio: ["pipe", "pipe", "ignore"] });
		} catch {
			done("");
			return;
		}
		// A daemon that does not answer must not hold pi up.
		const timer = setTimeout(() => {
			child.kill("SIGKILL");
			done("");
		}, REPORT_TIMEOUT_MS);
		const finish = () => {
			clearTimeout(timer);
			done(out);
		};
		child.on("error", finish);
		child.on("close", finish);
		child.stdout.setEncoding("utf8");
		child.stdout.on("data", (chunk) => {
			out += chunk;
		});
		child.stdin.on("error", () => {});
		child.stdin.end(input ?? "");
	});
}

/** The reports not sent yet: one at a time, in the order of the events. */
let reports = Promise.resolve();

/**
 * Tell the daemon about an event; the context it answers with, if any.
 * Never rejects. The payload is taken now, sent after the reports before.
 */
function report(name, payload) {
	const input = JSON.stringify({ hook_event_name: name, ...payload });
	const sent = reports
		.then(() => tam(["hook-notify"], input))
		.then((out) => {
			try {
				return JSON.parse(out).hookSpecificOutput.additionalContext ?? null;
			} catch {
				return null;
			}
		});
	reports = sent;
	return sent;
}

/** The spaces pi reads as plain ones in a tool's path. */
const UNICODE_SPACES = /[\u00A0\u2000-\u200A\u202F\u205F\u3000]/g;

/**
 * The file a tool's `path` names, as pi's file tools resolve it
 * (`resolveToCwd`): unicode spaces as spaces, one leading `@` dropped, `~`
 * expanded, a `file://` URL as its path, relative to `cwd`.
 */
function toolPath(path, cwd) {
	let p = path.replace(UNICODE_SPACES, " ");
	if (p.startsWith("@")) p = p.slice(1);
	if (p === "~") p = homedir();
	else if (p.startsWith("~/")) p = join(homedir(), p.slice(2));
	if (/^file:\/\//.test(p)) p = fileURLToPath(p);
	return resolve(cwd, p);
}

/**
 * `path` with its links resolved: for a file not there yet (one `write`
 * creates), its nearest existing directory's, the rest appended, and a
 * dangling link followed as writing through it would. `null` when nothing
 * resolves.
 */
function real(path, links = 0) {
	const rest = [];
	let at = path;
	for (;;) {
		try {
			at = realpathSync.native(at);
			break;
		} catch {}
		const up = dirname(at);
		if (up === at) return null;
		rest.unshift(basename(at));
		at = up;
	}
	if (!rest.length) return at;
	let target = null;
	try {
		target = readlinkSync(join(at, rest[0]));
	} catch {}
	if (target === null || links >= 40) return join(at, ...rest);
	return real(join(resolve(at, target), ...rest.slice(1)), links + 1);
}

/** Whether `path` is `dir` or below it (both resolved). */
function within(path, dir) {
	return path === dir || path.startsWith(dir.endsWith(sep) ? dir : dir + sep);
}

/** The text of a message's content. */
function textOf(message) {
	const content = message?.content;
	if (typeof content === "string") return content;
	if (!Array.isArray(content)) return "";
	return content
		.filter((block) => block?.type === "text" && typeof block.text === "string")
		.map((block) => block.text)
		.join("\n");
}

export default function (pi) {
	// Whatever the agent: pi refuses to start on a flag nothing registered.
	pi.registerFlag(READ_ONLY_FLAG, {
		type: "string",
		description: "Directories the agent may read but not edit, as a JSON array (tam)",
	});
	if (!AGENT) return;

	/** This runtime's session was torn down: `pi` and its contexts are stale. */
	let dead = false;
	/** The daemon's `SessionStart` note, injected into the next run. */
	let note = null;
	/** This run's prompt was reported at `before_agent_start`: its message
	 * is not reported again when the run takes it. */
	let prompted = false;
	/** This run's last assistant message, and its last text. */
	let lastAssistant = null;
	let replied = "";
	/** The running `tam inbox-wait`, if any (the newest waiter wins). */
	let waiter = null;
	/** Messages handed over that pi has not taken yet (`sent`: given to pi
	 * since the last retry; `sends`: how many times in all). */
	const inbox = [];
	/** A compaction runs: pi refuses prompts meanwhile. */
	let compacting = false;
	/** The tool calls in flight, not a tool's own calls: name, input,
	 * whether they got past tam's `tool_call` (to the other extensions'),
	 * and whether `tool_result` saw them. */
	const calls = new Map();
	/** The other members' worktrees, as tam named them and resolved: read
	 * at each session start (pi has the flag's value only then). */
	let readOnly = [];
	/** The last call `tool_call` saw: another extension's dialog that
	 * opens now is about it (tam's handlers run first). */
	let gating = null;
	/** A dialog was reported as what the agent waits on. */
	let waiting = false;

	/** The directories of the `--tam-read-only` flag, resolved (as given
	 * when they cannot be). */
	const readOnlyDirs = () => {
		try {
			const dirs = JSON.parse(pi.getFlag(READ_ONLY_FLAG) || "[]");
			return dirs
				.filter((dir) => typeof dir === "string")
				.map((dir) => ({ dir, real: real(dir) ?? resolve(dir) }));
		} catch {
			return [];
		}
	};

	/**
	 * Why tam refuses a tool call: an `edit` or `write` of a file in another
	 * member's worktree, as Claude's settings deny. `null` for any other,
	 * and for a path pi cannot resolve either (its tool fails the call).
	 */
	const refusal = (event, ctx) => {
		try {
			const path = event.input?.path;
			if (!readOnly.length || !FILE_TOOLS.includes(event.toolName) || typeof path !== "string") {
				return null;
			}
			const file = real(toolPath(path, ctx.cwd));
			const peer = file && readOnly.find((ro) => within(file, ro.real));
			if (!peer) return null;
			return (
				`tam refused this ${event.toolName}: ${path} is in ${peer.dir}, another member's ` +
				"worktree, which you can read but not edit. Ask that member for the change instead " +
				"(tam msg; tam peers says whose worktree it is)."
			);
		} catch {
			return null;
		}
	};

	/** Call pi unless this runtime is gone; never throws. */
	const live = (call) => {
		if (dead) return;
		try {
			call();
		} catch {}
	};

	/** What every event tells the daemon about the session it is in. */
	const session = (ctx) => {
		try {
			const out = { session_id: ctx.sessionManager.getSessionId() };
			// pi writes a relative `sessionDir` where it runs.
			const file = ctx.sessionManager.getSessionFile();
			if (file) out.transcript_path = resolve(file);
			return out;
		} catch {
			return {};
		}
	};

	/** How full the model's context is, when pi knows (not right after a
	 * compaction, until the next response). */
	const usage = (ctx) => {
		try {
			const used = ctx.getContextUsage();
			if (used?.tokens == null || !used.contextWindow) return {};
			return { context_tokens: used.tokens, context_window: used.contextWindow };
		} catch {
			return {};
		}
	};

	/** Whether pi waits at its prompt (`fallback` if it cannot say). */
	const idle = (ctx, fallback) => {
		try {
			return ctx.isIdle();
		} catch {
			return fallback;
		}
	};

	/** Whether the session has a conversation (a resumed one). */
	const conversation = (ctx) => {
		try {
			return ctx.sessionManager.getBranch().some((entry) => entry.type === "message");
		} catch {
			return false;
		}
	};

	/** Give the agent `text` as hidden context, read at its next step. */
	const inject = (text) => {
		if (!text) return;
		live(() =>
			pi.sendMessage({ customType: "tam", content: text, display: false }, { deliverAs: "steer" }),
		);
	};

	/**
	 * Hold a note from the daemon for the next run's first message, or give
	 * it to a run already going.
	 */
	const keep = (text, ctx) => {
		if (idle(ctx, true)) note = text;
		else inject(text);
	};

	/**
	 * Give pi the messages handed over: a user message, which starts a run
	 * when idle and is read at the next step of a busy one ("steer"). pi
	 * reports a refusal elsewhere (during a compaction), so a message stays
	 * until the `input` event shows pi took it, and is given again after a
	 * compaction and when a run settles: once. Another extension may change
	 * or swallow its text before tam sees it, and a message given at every
	 * settle would start a run that settles and gives it again, for ever.
	 * One given up on is still the daemon's: queued again when the session
	 * ends.
	 */
	const deliver = () => {
		if (compacting) return;
		for (const message of inbox) {
			if (message.sent) continue;
			message.sent = true;
			message.sends += 1;
			live(() => pi.sendUserMessage(message.text, { deliverAs: "steer" }));
		}
	};
	const redeliver = () => {
		for (let at = inbox.length - 1; at >= 0; at--) {
			if (inbox[at].sends >= MAX_SENDS) inbox.splice(at, 1);
			else inbox[at].sent = false;
		}
		deliver();
	};

	/**
	 * Hand the agent the messages waiting for it. `tam inbox-wait` holds a
	 * connection to the daemon and prints them on stderr, exiting 2. Armed
	 * when its session starts and after each run settles, as Claude's inbox
	 * hooks are; killed with the session.
	 */
	const arm = () => {
		if (waiter || dead) return;
		let child;
		try {
			child = spawn(TAM, ["inbox-wait"], { stdio: ["ignore", "ignore", "pipe"] });
		} catch {
			return;
		}
		let out = "";
		waiter = child;
		child.stderr.setEncoding("utf8");
		child.stderr.on("data", (chunk) => {
			out += chunk;
		});
		child.on("error", () => {
			if (waiter === child) waiter = null;
		});
		child.on("close", (code) => {
			if (waiter === child) waiter = null;
			if (dead || code !== 2 || !out.trim()) return;
			inbox.push({ text: out, sent: false, sends: 0 });
			deliver();
		});
	};

	pi.on("project_trust", async (event, ctx) => {
		// tam never decides trust. pi asks only with a terminal, and only
		// when no decision was taken; the next `SessionStart` ends it.
		if (!dead && ctx.hasUI && (await asksTrust(event.cwd))) {
			report("PiTrust", { cwd: event.cwd });
		}
		return { trusted: "undecided" };
	});

	pi.on("session_start", async (event, ctx) => {
		readOnly = readOnlyDirs();
		compacting = false;
		// Claude's sources: `--session` and `--continue` start pi with
		// reason `startup`, in a session that already has a conversation.
		let source = "clear";
		if (event.reason !== "new") source = conversation(ctx) ? "resume" : "startup";
		const context = await report("SessionStart", {
			...session(ctx),
			source,
			// At its prompt, unless a prompt from the command line follows
			// (unknown: the silence fallback says so).
			idle: idle(ctx, false),
			...usage(ctx),
		});
		if (dead) return;
		if (context) keep(context, ctx);
		arm();
	});

	pi.on("session_before_compact", () => {
		compacting = true;
	});

	pi.on("session_compact", async (_event, ctx) => {
		// As Claude's SessionStart on a compaction: the note again, in the
		// compacted session.
		const context = await report("SessionStart", { ...session(ctx), source: "compact" });
		if (context) keep(context, ctx);
		compacting = false;
		// pi takes prompts once the compaction is over, after this handler.
		setTimeout(() => {
			if (!dead) redeliver();
		}, 0);
	});

	pi.on("session_compact_failed", () => {
		compacting = false;
		setTimeout(() => {
			if (!dead) redeliver();
		}, 0);
	});

	pi.on("session_shutdown", async (_event, ctx) => {
		const payload = session(ctx);
		dead = true;
		// Its messages go to the next session's waiter (or back to the
		// queue): this one could only hand them to a stale `pi`.
		if (waiter) {
			waiter.kill();
			waiter = null;
		}
		await report("SessionEnd", payload);
	});

	pi.on("input", (event) => {
		if (event.source !== "extension") return;
		const text = String(event.text ?? "").trim();
		const at = inbox.findIndex((message) => message.text.trim() === text);
		if (at >= 0) inbox.splice(at, 1);
	});

	pi.on("before_agent_start", async (event, ctx) => {
		// Every run starts here: a prompt (typed, from the command line, a
		// message delivered while idle), or another extension's message
		// (`pi.sendMessage(..., { triggerTurn: true })`), which is no user
		// turn. A prompt's answer may carry what changed in its task (a member
		// joined, a merge, a split).
		prompted = event.messageType === "user";
		const change = prompted
			? await report("UserPromptSubmit", { ...session(ctx), prompt: event.prompt ?? "" })
			: await report("PiRunStart", session(ctx));
		const texts = [change, note].filter(Boolean);
		if (!texts.length || dead) return;
		note = null;
		return {
			message: { customType: "tam", content: texts.join("\n\n"), display: false },
		};
	});

	pi.on("message_end", async (event, ctx) => {
		const message = event.message;
		if (message?.role === "assistant") {
			lastAssistant = message;
			const text = textOf(message);
			if (text) replied = text;
			return;
		}
		if (message?.role !== "user") return;
		// The prompt that started the run was reported already. The others
		// were typed while it ran, or are messages delivered meanwhile: they
		// show only now, when the run takes them.
		if (prompted) {
			prompted = false;
			return;
		}
		inject(await report("UserPromptSubmit", { ...session(ctx), prompt: textOf(message) }));
	});

	pi.on("tool_execution_start", (event) => {
		if (event.parentToolCallId) return;
		calls.set(event.toolCallId, { name: event.toolName, input: event.args ?? {} });
	});

	pi.on("tool_call", (event, ctx) => {
		// tam's handler runs first: a call it refuses reaches no other
		// extension, and is no denial of theirs. A tool's own calls
		// (`ctx.executeTool`) are refused alike, and are part of it.
		const refused = refusal(event, ctx);
		const call = event.parentToolCallId ? undefined : calls.get(event.toolCallId);
		if (call) {
			call.input = event.input ?? call.input;
			if (!refused) {
				call.gated = true;
				gating = event.toolCallId;
			}
		}
		if (refused) return { block: true, reason: refused };
	});

	pi.on("tool_result", (event) => {
		const call = calls.get(event.toolCallId);
		if (call) call.ran = true;
	});

	pi.on("tool_execution_end", async (event, ctx) => {
		if (event.parentToolCallId) return;
		const call = calls.get(event.toolCallId);
		calls.delete(event.toolCallId);
		if (gating === event.toolCallId) gating = null;
		const tool = { tool_name: event.toolName, tool_input: call?.input ?? {} };
		// Refused before it ran: past tam's `tool_call`, another extension's
		// blocked it (an interrupt ends calls the same way).
		let aborted = false;
		try {
			aborted = ctx.signal?.aborted === true;
		} catch {}
		if (call?.gated && !call.ran && event.isError && !aborted) {
			report("PermissionDenied", {
				...session(ctx),
				...tool,
				reason: textOf(event.result),
			});
		}
		const context = await report("PostToolUse", { ...session(ctx), ...tool, ...usage(ctx) });
		// What changed in its task (a member joined, a merge, a split), if
		// anything: read at the next step.
		inject(context);
	});

	pi.on("ui_prompt_start", (event, ctx) => {
		if (dead) return;
		// Another extension's dialog: about the tool call it gates, or a
		// question of its own. A custom screen outside a tool call need
		// not wait on the user (a picker, a viewer).
		const call = gating ? calls.get(gating) : undefined;
		if (!call && event.kind === "custom") return;
		waiting = true;
		report("PiDialogStart", {
			...session(ctx),
			kind: event.kind,
			...(event.title ? { title: event.title } : {}),
			...(call ? { tool_name: call.name, tool_input: call.input } : {}),
		});
	});

	pi.on("ui_prompt_end", (_event, ctx) => {
		if (!waiting || dead) return;
		waiting = false;
		report("PiDialogEnd", { ...session(ctx), idle: idle(ctx, false) });
	});

	pi.on("agent_settled", async (event, ctx) => {
		// What this run said: a run that committed no answer has none,
		// never the previous run's; an interrupted one has none either.
		const last = lastAssistant;
		const text = replied;
		lastAssistant = null;
		replied = "";
		prompted = false;
		compacting = false;
		if (event.aborted) {
			await report("PiAborted", { ...session(ctx), ...usage(ctx) });
		} else if (last?.stopReason === "error") {
			await report("StopFailure", {
				...session(ctx),
				error: "error",
				error_details: last.errorMessage ?? "",
			});
		} else {
			await report("Stop", { ...session(ctx), last_assistant_message: text, ...usage(ctx) });
		}
		if (dead) return;
		redeliver();
		arm();
	});
}
