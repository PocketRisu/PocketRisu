import { MCPClientLike } from "./internalmcp";
import type { MCPTool, RPCToolCallContent } from "./mcplib";

export const registeredCustomPluginMCPs: Map<string, CustomPluginMCPClient> = new Map();

export class CustomPluginMCPClient extends MCPClientLike {

    readonly owner?: string;
    #getToolList: () => Promise<MCPTool[]>;
    #callTool: (toolName: string, content: any) => Promise<RPCToolCallContent[]>;
    constructor(arg: {
        identifier: string;
        name: string;
        version: string;
        description: string;
        owner?: string;
        getToolList: () => Promise<MCPTool[]>;
        callTool: (toolName: string, content: any) => Promise<RPCToolCallContent[]>;
    }) {
        super(arg.identifier);
        this.owner = arg.owner;
        this.serverInfo.serverInfo.name = arg.name;
        this.serverInfo.serverInfo.version = arg.version;
        this.serverInfo.instructions = arg.description;
        this.#getToolList = arg.getToolList;
        this.#callTool = arg.callTool;
    }

    async getToolList() {
        return await this.#getToolList();
    }

    async callTool(toolName: string, args: any) {
        return await this.#callTool(toolName, args);
    }

}

export async function registerMCPModule(arg: {
    identifier: string;
    name: string;
    version: string;
    description: string;
}, 
    getToolList: () => Promise<MCPTool[]>,
    callTool: (toolName: string, content: any) => Promise<RPCToolCallContent[]>,
    owner?: string,
) {
    if (!arg.identifier.startsWith('plugin:')) {
        throw new Error(`MCP module identifier must start with 'plugin:'.`);
    }
    const existing = registeredCustomPluginMCPs.get(arg.identifier);
    if (existing?.owner && owner && existing.owner !== owner) {
        throw new Error(`MCP module '${arg.identifier}' is owned by another plugin.`);
    }
    const client = new CustomPluginMCPClient({
        ...arg,
        owner,
        getToolList,
        callTool,
    });
    registeredCustomPluginMCPs.set(arg.identifier, client);
}

export async function unregisterMCPModule(identifier: string, owner?: string) {
    const existing = registeredCustomPluginMCPs.get(identifier);
    if (!existing) return;
    if (existing.owner && owner && existing.owner !== owner) {
        throw new Error(`MCP module '${identifier}' is owned by another plugin.`);
    }
    registeredCustomPluginMCPs.delete(identifier);
}