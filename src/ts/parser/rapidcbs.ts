import {
	initPanpkaRcbs,
	type RCBSArgs,
	type RCBSHost,
	rcbsChatParser,
} from "@panpka/rapidcbs";
import wasmUrl from "@panpka/rapidcbs/rcbs.wasm?url";
import { get } from "svelte/store";
import { getModelInfo } from "../model/modellist";
import { LLMFlags, LLMFormat } from "../model/types";
import { getModuleLorebooks, getModules } from "../process/modules";
import { getCachedFullAssetManifest } from "../storage/assetManifestCache";
import {
	appVer,
	type Chat,
	type Database,
	type character,
	type loreBook,
	type Message,
} from "../storage/database.svelte";
import {
	CurrentTriggerIdStore,
	DBState,
	selectedCharID,
} from "../stores.svelte";
import { getPersonaPrompt, getUserName } from "../util";
import {
	getChatVar,
	getChatVarOf,
	getGlobalChatVar,
	setChatVar,
} from "./chatVar.svelte";
import type { risuChatParser } from "./parser.svelte";

type ParserArg = Parameters<typeof risuChatParser>[1];
type TextKey = Parameters<RCBSHost<unknown>["getText"]>[0];
type BoolKey = Parameters<RCBSHost<unknown>["getBool"]>[0];
type ListKey = Parameters<RCBSHost<unknown>["getListItem"]>[0];

interface RenderArgs
	extends RCBSArgs,
		Pick<
			ParserArg,
			"chatID" | "chara" | "consistantChar" | "cbsConditions" | "role"
		> {
	db: Database;
	modelInfo?: ReturnType<typeof getModelInfo>;
	pendingVars: Map<string, string | undefined>;
	lists: Partial<Record<ListKey, readonly unknown[]>>;
}

const selected = (db: Database) => db.characters?.[get(selectedCharID)];
const selectedChat = (db: Database) => {
	const char = selected(db);
	return char?.chats?.[char.chatPage];
};
const argCharacter = ({ chara, db }: RenderArgs): character | undefined =>
	chara && typeof chara !== "string" ? chara : selected(db);
const characterText = (
	args: RenderArgs,
	field: "personality" | "desc" | "scenario" | "exampleMessage",
) => {
	const char = argCharacter(args);
	// Missing fields on older cards are blank. Without a card, leave the tag unresolved.
	return char ? char[field] ?? "" : undefined;
};
const model = (args: RenderArgs) =>
	(args.modelInfo ??= getModelInfo(args.db.aiModel));
const findModule = (name: string) =>
	getModules().find((module) => module.namespace === name);
const moduleAssets = (name: string) => {
	const module = findModule(name);
	return (
		module?.assets ?? getCachedFullAssetManifest(module?.assetManifest?.id)
	);
};
const characterAssets = (char: character | undefined) =>
	char?.additionalAssets ??
	getCachedFullAssetManifest(char?.additionalAssetManifest?.id);

const texts: Record<TextKey, (args: RenderArgs) => string | undefined> = {
	userName: (args) => (args.consistantChar ? "username" : getUserName()),
	persona: () => getPersonaPrompt(),
	charName: ({ consistantChar, db, chara }) => {
		if (consistantChar) return "botname";
		const char = selected(db);
		if (char) return char.nickname || char.name;
		return typeof chara === "string" ? chara : chara?.name;
	},
	charId: ({ db }) => selected(db)?.chaId,
	chatId: ({ db }) => selectedChat(db)?.id,
	personality: (args) => characterText(args, "personality"),
	description: (args) => characterText(args, "desc"),
	scenario: (args) => characterText(args, "scenario"),
	exampleMsg: (args) => characterText(args, "exampleMessage"),
	authorNote: ({ db }) => {
		const note = selectedChat(db)?.note;
		if (note) return note;
		for (const item of db.promptTemplate ?? []) {
			if (item.type === "authornote" && item.defaultText)
				return item.defaultText;
		}
		return "";
	},
	currentRole: (args) => args.cbsConditions?.chatRole || undefined,
	defaultRole: (args) => args.role,
	greeting: ({ db }) => {
		const chat = selectedChat(db);
		if (!chat) return undefined;
		// An older chat may still point to a deleted alternate greeting.
		return (chat.fmIndex === -1
			? selected(db)?.firstMessage
			: selected(db)?.alternateGreetings?.[chat.fmIndex]) ?? "";
	},
	greetingIndex: ({ db }) => selectedChat(db)?.fmIndex?.toString(),
	mainPrompt: ({ db }) => db.mainPrompt,
	jailbreak: ({ db }) => db.jailbreak,
	globalNote: ({ db }) => db.globalNote,
	triggerId: () => get(CurrentTriggerIdStore) ?? undefined,
	version: () => appVer,
	platform: () => "node",
	hostLanguage: ({ db }) => db.language,
	browserLanguage: () => navigator.language,
	screenWidth: () => window.innerWidth.toString(),
	screenHeight: () => window.innerHeight.toString(),
	maxContext: ({ db }) => db.maxContext?.toString(),
	modelFullName: (args) => model(args).name ?? model(args).id,
	modelShortName: (args) => model(args).shortName ?? model(args).name ?? model(args).id,
	modelInternalId: (args) => model(args).internalID ?? model(args).id,
	mainModel: ({ db }) => db.aiModel,
	auxModel: ({ db }) => db.subModel,
	modelFormat: (args) => model(args).format?.toString(),
	modelProvider: (args) => model(args).provider?.toString(),
	modelTokenizer: (args) => model(args).tokenizer?.toString(),
};

const bools: Record<BoolKey, (args: RenderArgs) => boolean> = {
	isGroup: ({ db }) => !selected(db),
	isCharGroup: () => false,
	isMobile: () => false,
	isGreeting: (args) => !!args.cbsConditions?.firstmsg,
	jailbreakOn: ({ db }) => !!db.jailbreakToggle,
	canPrefill: (args) => {
		if (!args.db.aiModel) return false;
		const { format, flags } = model(args);
		return format === LLMFormat.Anthropic ||
			format === LLMFormat.AnthropicLegacy
			? flags.includes(LLMFlags.hasPrefill)
			: args.db.aiModel.startsWith("claude");
	},
};

const lists: Record<
	ListKey,
	(args: RenderArgs) => readonly unknown[] | undefined
> = {
	messages: ({ db }) => selectedChat(db)?.message,
	messageTexts: ({ db }) => selectedChat(db)?.message,
	messageRoles: ({ db }) => selectedChat(db)?.message,
	emotions: ({ db }) => selected(db)?.emotionImages,
	assets: ({ db }) => characterAssets(selected(db)),
	displays: ({ db }) => {
		const char = selected(db);
		if (!char) return undefined;
		if (!char.prebuiltAssetCommand) return [];
		const excludes = char.prebuiltAssetExclude ?? [];
		return (
			characterAssets(char)?.filter((asset) => !excludes.includes(asset[1])) ?? []
		);
	},
	charLorebooks: (args) => {
		const char = argCharacter(args);
		return char ? char.globalLore ?? [] : undefined;
	},
	chatLorebooks: ({ db }) => {
		const chat = selectedChat(db);
		return chat ? chat.localLore ?? [] : undefined;
	},
	moduleLorebooks: () => getModuleLorebooks(),
};

const listItems: Record<ListKey, (item: never) => string> = {
	messages: (message: Message) => JSON.stringify(message),
	messageTexts: (message: Message) => message.data,
	messageRoles: (message: Message) => message.role,
	emotions: (image: string[]) => image[0],
	assets: (asset: string[]) => asset[0],
	displays: (asset: string[]) => asset[0],
	charLorebooks: (lore: loreBook) => JSON.stringify(lore),
	chatLorebooks: (lore: loreBook) => JSON.stringify(lore),
	moduleLorebooks: (lore: loreBook) => JSON.stringify(lore),
};

const list = (key: ListKey, args: RenderArgs) =>
	(args.lists[key] ??= lists[key](args));

const host: RCBSHost<RenderArgs> = {
	getText: (key, args) => texts[key](args) ?? undefined,
	getBool: (key, args) => bools[key](args),
	getListItem: (key, at, args) => {
		const item = list(key, args)?.[at];
		return item === undefined ? undefined : listItems[key](item as never);
	},
	getListLen: (key, args) => list(key, args)?.length,
	// Like upstream, chat variables belong to the active chat even with a supplied DB.
	setChatVar: (key, value, args) => {
		args.pendingVars.set(key, value);
	},
	getChatVar: (key, args) => {
		if (!args.pendingVars.has(key)) return getChatVar(key);
		return (
			args.pendingVars.get(key) ??
			getChatVarOf(
				{ scriptstate: {} } as Chat,
				key,
				selected(DBState.db)?.defaultVariables,
			)
		);
	},
	getGlobalVar: (key) => getGlobalChatVar(key),
	getCurrIndex: ({ chatID }) => (chatID >= 0 ? chatID : undefined),
	getLastMsg: (role, end, { db }) => {
		const messages = selectedChat(db)?.message;
		if (!messages) return undefined;
		for (let i = Math.min(end, messages.length) - 1; i >= 0; i--) {
			if (messages[i]?.role === role) return i;
		}
		return undefined;
	},
	getMsgTime: (at, { db }) => {
		const message = selectedChat(db)?.message?.[at];
		return message && (message.time ?? null);
	},
	isModuleEnabled: (name) => findModule(name) !== undefined,
	getModuleAsset: (name, at) => moduleAssets(name)?.[at]?.[0],
	getModuleAssetLen: (name) => moduleAssets(name)?.length,
};

let ready = false;

export async function loadRapidCBS(): Promise<void> {
	try {
		await initPanpkaRcbs(wasmUrl, host);
		ready = true;
	} catch (error) {
		console.error(
			"Failed to load RapidCBS, using the legacy CBS parser",
			error,
		);
	}
}

export function tryRapidCBS(
	text: string,
	arg: ParserArg,
	db: Database,
	chara: character | string | null,
): string | null {
	if (!ready || db?.useLegacyCBS) return null;
	// The legacy parser is calling itself, so let it finish.
	if (arg.functions || arg.var || arg.callStack) return null;
	const pendingVars: RenderArgs["pendingVars"] = new Map();
	let output: string;
	try {
		output = rcbsChatParser<RenderArgs>(text, {
			...arg,
			db,
			chara,
			compat: "panpka",
			pendingVars,
			lists: {},
		});
	} catch (error) {
		// As upstream does, stop on resource limits instead of replaying the same input in JS.
		const message = error instanceof Error ? error.message : String(error);
		if (message.includes("depth budget")) return "ERROR: Call stack limit reached";
		if (message.includes("alloc budget")) return "ERROR: Allocation limit reached";
		console.error("RapidCBS failed, using the legacy CBS parser", error);
		return null;
	}
	if (pendingVars.size && selectedChat(DBState.db)) {
		for (const [key, value] of pendingVars) setChatVar(key, value);
	}
	return output;
}
