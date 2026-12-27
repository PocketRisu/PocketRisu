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
	pendingVars: Map<string, string | undefined>;
	lists: Partial<Record<ListKey, readonly unknown[]>>;
}

const selected = () => DBState.db.characters?.[get(selectedCharID)];
const selectedChat = () => {
	const char = selected();
	return char?.chats?.[char.chatPage];
};
const argCharacter = ({ chara }: RenderArgs): character =>
	chara && typeof chara !== "string" ? chara : selected();
const model = () => getModelInfo(DBState.db.aiModel);
const findModule = (name: string) =>
	getModules().find((module) => module.namespace === name);
const moduleAssets = (name: string) => {
	const module = findModule(name);
	return (
		module?.assets ?? getCachedFullAssetManifest(module?.assetManifest?.id)
	);
};
const characterAssets = () =>
	selected()?.additionalAssets ??
	getCachedFullAssetManifest(selected()?.additionalAssetManifest?.id);

const texts: Record<TextKey, (args: RenderArgs) => string | undefined> = {
	userName: (args) => (args.consistantChar ? "username" : getUserName()),
	persona: () => getPersonaPrompt(),
	charName: (args) =>
		args.consistantChar ? "botname" : selected()?.nickname || selected()?.name ||
			(typeof args.chara === "string" ? args.chara : args.chara?.name),
	charId: () => selected()?.chaId,
	chatId: () => selectedChat()?.id,
	personality: (args) => argCharacter(args)?.personality ?? "",
	description: (args) => argCharacter(args)?.desc ?? "",
	scenario: (args) => argCharacter(args)?.scenario ?? "",
	exampleMsg: (args) => argCharacter(args)?.exampleMessage ?? "",
	authorNote: () => {
		if (selectedChat()?.note) return selectedChat()?.note;
		for (const item of DBState.db.promptTemplate ?? []) {
			if (item.type === "authornote" && item.defaultText)
				return item.defaultText;
		}
		return "";
	},
	currentRole: (args) => args.cbsConditions?.chatRole || undefined,
	defaultRole: (args) => args.role,
	greeting: () => {
		const chat = selectedChat();
		if (!chat) return undefined;
		// An older chat may still point to a deleted alternate greeting.
		return (chat.fmIndex === -1
			? selected()?.firstMessage
			: selected()?.alternateGreetings?.[chat.fmIndex]) ?? "";
	},
	greetingIndex: () => selectedChat()?.fmIndex?.toString(),
	mainPrompt: () => DBState.db.mainPrompt ?? "",
	jailbreak: () => DBState.db.jailbreak ?? "",
	globalNote: () => DBState.db.globalNote ?? "",
	triggerId: () => get(CurrentTriggerIdStore) ?? undefined,
	version: () => appVer,
	platform: () => "node",
	hostLanguage: () => DBState.db.language,
	browserLanguage: () => navigator.language,
	screenWidth: () => window.innerWidth.toString(),
	screenHeight: () => window.innerHeight.toString(),
	maxContext: () => DBState.db.maxContext?.toString(),
	modelFullName: () => model().name ?? model().id,
	modelShortName: () => model().shortName ?? model().name ?? model().id,
	modelInternalId: () => model().internalID ?? model().id,
	mainModel: () => DBState.db.aiModel,
	auxModel: () => DBState.db.subModel,
	modelFormat: () => model().format.toString(),
	modelProvider: () => model().provider.toString(),
	modelTokenizer: () => model().tokenizer.toString(),
};

const bools: Record<BoolKey, (args: RenderArgs) => boolean> = {
	isGroup: () => !selected(),
	isCharGroup: () => false,
	isMobile: () => false,
	isGreeting: (args) => !!args.cbsConditions?.firstmsg,
	jailbreakOn: () => !!DBState.db.jailbreakToggle,
	canPrefill: () => {
		const { format, flags } = model();
		return format === LLMFormat.Anthropic ||
			format === LLMFormat.AnthropicLegacy
			? flags.includes(LLMFlags.hasPrefill)
			: DBState.db.aiModel.startsWith("claude");
	},
};

const lists: Record<
	ListKey,
	(args: RenderArgs) => readonly unknown[] | undefined
> = {
	messages: () => selectedChat()?.message,
	messageTexts: () => selectedChat()?.message,
	messageRoles: () => selectedChat()?.message,
	emotions: () => selected()?.emotionImages,
	assets: () => characterAssets(),
	displays: () => {
		if (!selected()?.prebuiltAssetCommand) return [];
		const excludes = selected()?.prebuiltAssetExclude ?? [];
		return (
			characterAssets()?.filter((asset) => !excludes.includes(asset[1])) ?? []
		);
	},
	charLorebooks: (args) => argCharacter(args)?.globalLore ?? [],
	chatLorebooks: () => selectedChat()?.localLore ?? [],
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
				selected()?.defaultVariables,
			)
		);
	},
	getGlobalVar: (key) => getGlobalChatVar(key),
	getCurrIndex: ({ chatID }) => (chatID >= 0 ? chatID : undefined),
	getLastMsg: (role, end) => {
		const messages = selectedChat()?.message;
		if (!messages) return undefined;
		for (let i = Math.min(end, messages.length) - 1; i >= 0; i--) {
			if (messages[i]?.role === role) return i;
		}
		return undefined;
	},
	getMsgTime: (at) => {
		const message = selectedChat()?.message[at];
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

export function tryRapidCBS(text: string, arg: ParserArg): string | null {
	if (!ready || (arg.db ?? DBState.db)?.useLegacyCBS) return null;
	// The legacy parser is calling itself, so let it finish.
	if (arg.functions || arg.var || arg.callStack) return null;
	const pendingVars: RenderArgs["pendingVars"] = new Map();
	let output: string;
	try {
		output = rcbsChatParser<RenderArgs>(text, {
			...arg,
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
	if (pendingVars.size && selectedChat()) {
		for (const [key, value] of pendingVars) setChatVar(key, value);
	}
	return output;
}
