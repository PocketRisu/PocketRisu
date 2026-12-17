import { alertError, alertStore, alertWait, alertMd, alertConfirm, alertConfirmMulti, alertClear, waitAlert, notifySuccess, notifyInfo, notifyError } from "../alert";
import { fetchArchivedCharactersInline } from "../characterArchive"
import { LocalWriter, forageStorage, loadAssetManifestItems } from "../globalApi.svelte";
import { encodeRisuSaveLegacy } from "../storage/risuSave";
import { getDatabase, type Chat } from "../storage/database.svelte";
import { fetchChatFromServer } from "../storage/chatStorage";
import * as pluginStorageStore from "../plugins/pluginStorageStore";
import { language } from "src/lang";
import { reloadApp } from "../platform";
import { safeStructuredClone } from "../polyfill";

function formatBytes(bytes: number): string {
    if (bytes < 1024) return `${bytes} B`
    if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`
    if (bytes < 1024 * 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(1)} MB`
    return `${(bytes / (1024 * 1024 * 1024)).toFixed(2)} GB`
}

export async function SaveLocalBackup(){
    try {
        await forageStorage.downloadBackupExport()
        notifyInfo(language.backupBrowserDownloadStarted)
    } catch (error) {
        console.error(error)
        alertError('Failed')
    }
}

/**
 * Saves a settings-only backup — the full backup minus characters, chats and
 * inlay images. Intended for seeding a fresh instance: modules, plugins, prompt
 * presets, personas, lorebooks, theme and API keys all travel.
 *
 * Asks about module assets first. Asset-pack modules routinely hold thousands
 * of images, so for those users the module images — not the character library —
 * are what makes the file big, and it is worth one question rather than a
 * silent multi-GB download. Excluding them ships the module definitions with
 * their images missing, which is why it is never the default.
 *
 * The server does the trimming (see /api/backup/export?mode=settings) so the
 * character library never has to cross the network.
 */
export async function SaveSettingsOnlyBackup(){
    let includeModuleAssets = true
    try {
        alertWait(language.backupSettingsOnlyEstimating)
        const estimate = await forageStorage.settingsBackupEstimate()
        alertClear()

        const baseBytes = estimate.dbBytes + estimate.baseAssets.bytes
        if (estimate.moduleAssets.count > 0) {
            // The dialog supplies its own Cancel, so only the two real choices
            // go in here. Sizes sit on the buttons because that is the whole
            // decision being made.
            const choice = await alertConfirmMulti(
                language.backupSettingsOnly,
                [
                    language.backupSettingsOnlyWithModuleAssets(
                        formatBytes(baseBytes + estimate.moduleAssets.bytes),
                    ),
                    language.backupSettingsOnlyWithoutModuleAssets(formatBytes(baseBytes)),
                ],
                language.backupSettingsOnlyBreakdown(
                    formatBytes(baseBytes),
                    estimate.moduleAssets.moduleCount,
                    estimate.moduleAssets.count,
                    formatBytes(estimate.moduleAssets.bytes),
                ),
            )
            if (choice !== 0 && choice !== 1) return
            includeModuleAssets = choice === 0
        } else {
            // Nothing worth asking about — a plain confirm with the size.
            if (!(await alertConfirm(language.backupSettingsOnlyConfirm(formatBytes(baseBytes))))) return
        }
    } catch (error) {
        console.error(error)
        alertError(error instanceof Error ? error.message : 'Failed')
        return
    }

    try {
        await forageStorage.downloadBackupExport({ mode: 'settings', moduleAssets: includeModuleAssets })
        if (!includeModuleAssets) {
            alertMd(language.backupSettingsOnlyModuleAssetsSkipped)
        } else {
            notifyInfo(language.backupBrowserDownloadStarted)
        }
    } catch (error) {
        console.error(error)
        alertError('Failed')
    }
}

export async function SaveLocalBackupForUpstream(){
    try {
        await forageStorage.downloadBackupExport({ target: 'upstream' })
        notifyInfo(language.backupBrowserDownloadStarted)
    } catch (error) {
        console.error(error)
        alertError('Failed')
    }
}

/**
 * Saves a partial local backup with only critical assets.
 * 
 * Differences from SaveLocalBackup:
 * - Only includes profile images for characters/groups (excludes emotion images, additional assets, VITS files, CC assets)
 * - Additionally includes: persona icons, folder images, bot preset images
 * - Processes only assets in assetMap (selective) instead of all .png files in assets folder
 * - Faster and more efficient for quick backups
 * - Ideal for backing up core visual identity without bulk data
 */
export async function SavePartialLocalBackup(){
    // First confirmation: Explain the difference from regular backup
    const firstConfirm = await alertConfirm(language.partialBackupFirstConfirm)
    
    if (!firstConfirm) {
        return
    }
    
    // Second confirmation: Final warning about not saving assets
    const secondConfirm = await alertConfirm(language.partialBackupSecondConfirm)
    
    if (!secondConfirm) {
        return
    }
    
    alertWait("Saving partial local backup...")
    const writer = new LocalWriter()
    const r = await writer.init()
    if(!r){
        alertError('Failed')
        return
    }

    let closed = false
    try {
        const db = getDatabase({ snapshot: true })
        const assetMap = new Map<string, { charName: string, assetName: string }>()
        
        // Only collect main profile images for both characters and groups
        if (db.characters) {
            for (const char of db.characters) {
                if (!char) continue
                const charName = char.name ?? 'Unknown Character'
                
                // Save the main profile image (supports both character and group types)
                // Note: emotionImages are intentionally excluded from partial backup
                if (char.image) {
                    assetMap.set(char.image, { charName: charName, assetName: 'Profile Image' })
                }
            }
        }
        
        // Deactivated characters are not in db.characters; keep their profile images too.
        for (const stub of db.nodeOnlyArchivedCharacters ?? []) {
            if (stub?.image) {
                assetMap.set(stub.image, { charName: stub.name ?? 'Unknown Character', assetName: 'Profile Image' })
            }
        }
        // User icon
        if (db.userIcon) {
            assetMap.set(db.userIcon, { charName: 'User Settings', assetName: 'User Icon' })
        }
        
        // Persona icons
        if (db.personas) {
            for (const persona of db.personas) {
                if (persona && persona.icon) {
                    assetMap.set(persona.icon, { charName: 'Persona', assetName: `${persona.name} Icon` })
                }
            }
        }
        
        // Custom background
        if (db.customBackground) {
            assetMap.set(db.customBackground, { charName: 'User Settings', assetName: 'Custom Background' })
        }
        
        // Folder images in characterOrder
        if (db.characterOrder) {
            for (const item of db.characterOrder) {
                if (typeof item !== 'string' && item.img) {
                    assetMap.set(item.img, { charName: 'Folder', assetName: `${item.name} Folder Image` })
                }
                if (typeof item !== 'string' && item.imgFile) {
                    assetMap.set(item.imgFile, { charName: 'Folder', assetName: `${item.name} Folder Image File` })
                }
            }
        }
        
        // Bot preset images
        if (db.botPresets) {
            for (const preset of db.botPresets) {
                if (preset && preset.image) {
                    assetMap.set(preset.image, { charName: 'Preset', assetName: `${preset.name} Preset Image` })
                }
            }
        }
        
        const missingAssets: string[] = []

        const assetKeys = Array.from(assetMap.keys())

        for(let i=0;i<assetKeys.length;i++){
            const key = assetKeys[i]
            let message = `Saving partial local backup... (${i + 1} / ${assetKeys.length})`
            if (missingAssets.length > 0) {
                const skippedItems = missingAssets.map(key => {
                    const assetInfo = assetMap.get(key);
                    return assetInfo ? `'${assetInfo.assetName}' from ${assetInfo.charName}` : `'${key}'`;
                }).join(', ');
                message += `\n(Skipping... ${skippedItems})`;
            }
            alertWait(message)

            if(!key || !key.endsWith('.png')){
                continue
            }

            const data = await forageStorage.getItem(key) as unknown as Uint8Array

            if (data) {
                await writer.writeBackup(key, data)
            } else {
                missingAssets.push(key)
            }
        }

        // Reassemble full chats from server for placeholders (runtime lazy load)
        alertWait(`Saving partial local backup... (Assembling chat data)`)
        const dbCopy = safeStructuredClone({ ...db, account: undefined })
        for (const module of dbCopy.modules ?? []) {
            if (!module?.assetManifest) continue
            module.assets = await loadAssetManifestItems(module.assetManifest) as [string, string, string][]
            delete module.assetManifest
        }
        for (const char of dbCopy.characters ?? []) {
            if (char?.additionalAssetManifest) {
                char.additionalAssets = await loadAssetManifestItems(char.additionalAssetManifest) as [string, string, string][]
                delete char.additionalAssetManifest
            }
        }
        for (const persona of dbCopy.personas ?? []) {
            const embedded = persona?.embeddedModule
            if (!embedded?.assetManifest) continue
            embedded.assets = await loadAssetManifestItems(embedded.assetManifest) as [string, string, string][]
            delete embedded.assetManifest
        }
        for (const char of dbCopy.characters) {
            for (let i = 0; i < char.chats.length; i++) {
                const chat = char.chats[i]
                if (chat._placeholder && chat.id) {
                    const full = await fetchChatFromServer(char.chaId, i, chat.id)
                    if (full) {
                        char.chats[i] = full as Chat
                    } else {
                        throw new Error(`Chat data missing for "${char.name}" / "${chat.name}" (${chat.id}). Backup aborted to prevent data loss.`)
                    }
                }
            }
        }
        // Deactivated characters live server-side; the .bin must carry them as
        // complete records exactly like the server export does. A missing payload
        // aborts the backup instead of silently dropping the character.
        if ((dbCopy.nodeOnlyArchivedCharacters ?? []).length > 0) {
            alertWait(`Saving partial local backup... (Deactivated characters)`)
            const inline = await fetchArchivedCharactersInline()
            const present = new Set(dbCopy.characters.map((c) => c?.chaId))
            for (const c of inline) {
                if (!present.has(c.chaId)) dbCopy.characters.push(c)
            }
        }
        delete dbCopy.nodeOnlyArchivedCharacters
        // Plugin values live in the server kv, never in the client DB (the field
        // is always {}). Importing a .bin replaces plugin storage wholesale, so
        // the backup must carry every key or a restore wipes them.
        alertWait(`Saving partial local backup... (Assembling plugin data)`)
        dbCopy.pluginCustomStorage = await pluginStorageStore.snapshotAll()
        const dbData = encodeRisuSaveLegacy(dbCopy, 'compression')

        alertWait(`Saving partial local backup... (Saving database)`) 

        await writer.writeBackup('database.risudat', dbData)
        await writer.close()
        closed = true

        if (missingAssets.length > 0) {
            let message = 'Partial backup successful, but the following profile images were missing and skipped:\n\n'
            for (const key of missingAssets) {
                const assetInfo = assetMap.get(key)
                if (assetInfo) {
                    message += `* **${assetInfo.assetName}** (from *${assetInfo.charName}*)  \n  *File: ${key}*\n`
                } else {
                    message += `* **Unknown Asset**  \n  *File: ${key}*\n`
                }
            }
            alertMd(message)
        } else {
            notifySuccess('Success')
        }
    } catch (error) {
        console.error(error)
        if (!closed) {
            await writer.abort()
        }
        alertError(error instanceof Error ? error.message : 'Failed')
    }
}

/**
 * Mounts an offscreen `<input type="file">` synchronously before triggering `.click()`
 * so WebKit / WKWebView retains transient user activation and avoids detached-input bugs.
 */
function openHiddenFileInput(accept: string, onFile: (file: File) => void | Promise<void>) {
    const input = document.createElement('input');
    input.type = 'file';
    input.accept = accept;
    input.tabIndex = -1;
    input.setAttribute('aria-hidden', 'true');
    input.style.position = 'fixed';
    input.style.left = '-9999px';
    input.style.top = '0';
    input.style.width = '0';
    input.style.height = '0';
    input.style.opacity = '0';
    input.style.pointerEvents = 'none';

    let cleaned = false;
    const cleanup = () => {
        if (cleaned) return;
        cleaned = true;
        input.removeEventListener('cancel', onCancel);
        input.removeEventListener('change', onChange);
        input.remove();
    };
    const onCancel = () => {
        cleanup();
    };
    const onChange = () => {
        const file = input.files?.[0];
        cleanup();
        if (!file) {
            return;
        }
        void onFile(file);
    };

    input.addEventListener('cancel', onCancel, { once: true });
    input.addEventListener('change', onChange, { once: true });

    try {
        document.body.appendChild(input);
        input.click();
    } catch (error) {
        cleanup();
        throw error;
    }
}

export function LoadLocalBackup(){
    try {
        openHiddenFileInput('.bin', async (file) => {
            try {
                // Ask destructive confirmations only after the native picker returns a file,
                // because waiting on an async modal beforehand expires WebKit user activation.
                if (!(await alertConfirm(language.backupLoadConfirm))) return;
                if (!(await alertConfirm(language.backupLoadConfirm2))) return;

                alertWait(`Loading local Backup... (Uploading ${file.name})`);
                let result: Awaited<ReturnType<typeof forageStorage.importBackup>>
                try {
                    result = await forageStorage.importBackup(file, (loaded, total) => {
                        const progress = total > 0 ? ((loaded / total) * 100).toFixed(2) : '0.00'
                        alertWait(`Loading local Backup... (${progress}%)`)
                    })
                } catch (error) {
                    // The server rejected the file before replacing the database
                    // (encrypted upstream account backup, corrupt payload, ...).
                    // Explain why instead of surfacing it as an uncaught error.
                    console.error(error)
                    const code = (error as { code?: unknown })?.code
                    alertError(code === 'BACKUP_ENCRYPTED'
                        ? language.errors.backupEncryptedAccount
                        : String((error as Error)?.message ?? error))
                    return
                }
                const coldStorageWarnings = [
                    result.coldStorageFailed ? `${result.coldStorageFailed} character(s)` : '',
                    result.pluginStorageColdFailed ? `${result.pluginStorageColdFailed} plugin storage item(s)` : '',
                ].filter(Boolean)
                if (coldStorageWarnings.length > 0) {
                    alertError(`Warning: ${coldStorageWarnings.join(' and ')} could not be restored from cold storage. The imported save may be incomplete. The app will now reload.`)
                    await waitAlert()
                } else {
                    alertStore.set({
                        type: "wait",
                        msg: "Success, Refreshing your app."
                    });
                }
                reloadApp({ clearSearch: true })
            } catch (error) {
                console.error(error);
                alertError('Failed, Is file corrupted?')
            }
        });
    } catch (error) {
        console.error(error);
        alertError('Failed, Is file corrupted?')
    }
}

export async function ImportFromSaveZip() {
    try {
        openHiddenFileInput('.zip', async (file) => {
            try {
                if (!(await alertConfirm(language.importSaveFolderConfirmZip(file.name, formatBytes(file.size))))) return
                if (!(await alertConfirm(language.backupLoadConfirm2))) return

                alertWait(`Uploading ${file.name}...`)
                const result = await forageStorage.uploadSaveFolderZip(file, (loaded, total) => {
                    const progress = total > 0 ? ((loaded / total) * 100).toFixed(2) : '0.00'
                    alertWait(`Uploading ${file.name}... (${progress}%)`)
                })

                alertStore.set({
                    type: "wait",
                    msg: `${language.importSaveFolderSuccess} (${result.imported} files). Refreshing...`
                })
                reloadApp({ clearSearch: true })
            } catch (error) {
                console.error(error)
                alertError(error instanceof Error ? error.message : 'Import failed')
            }
        })
    } catch (error) {
        console.error(error)
        alertError(error instanceof Error ? error.message : 'Import failed')
    }
}

export async function CleanupMigratedFiles() {
    try {
        alertWait(language.importSaveFolderScanning)
        let scan: { count: number, totalSize: number }
        try {
            scan = await forageStorage.scanCleanup()
        } catch (error) {
            notifyError(error instanceof Error ? error.message : language.cleanupMigratedNotReady)
            return
        }

        if (scan.count === 0) {
            notifyInfo(language.cleanupMigratedNoFiles)
            return
        }

        const sizeStr = formatBytes(scan.totalSize)
        if (!(await alertConfirm(language.cleanupMigratedConfirm(scan.count, sizeStr)))) return

        alertWait(language.cleanupMigratedCleaning)
        const result = await forageStorage.executeCleanup()

        notifySuccess(language.cleanupMigratedSuccess(result.removed, formatBytes(result.freedBytes)))
    } catch (error) {
        console.error(error)
        notifyError(error instanceof Error ? error.message : 'Cleanup failed')
    }
}

// ── Server-side backup functions ─────────────────────────────────────────────

export async function SaveServerBackup() {
    try {
        alertWait(language.serverBackupSaving)
        const result = await forageStorage.saveServerBackup((current, total, bytes) => {
            const pct = total > 0 ? ((current / total) * 100).toFixed(1) : '0'
            const bytesStr = formatBytes(bytes)
            alertWait(`${language.serverBackupSaving} (${pct}% - ${bytesStr})`)
        })
        notifySuccess(language.serverBackupSaveSuccess(result.filename, formatBytes(result.size), result.dir))
    } catch (error) {
        console.error(error)
        alertError(error instanceof Error ? error.message : 'Server backup failed')
    }
}
