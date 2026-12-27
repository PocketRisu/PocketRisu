<p align="center">
  <a href="../en/install.md">English</a> | <a href="../ko/install.md">한국어</a> | <strong>Deutsch</strong> | <a href="../cn/install.md">简体中文</a> | <a href="../es/install.md">Español</a> | <a href="../vi/install.md">Tiếng Việt</a> | <a href="../zh-Hant/install.md">繁體中文</a>
</p>

# Installationsanleitung

> 🌐 Diese Anleitung wurde maschinell übersetzt. Für die genauesten Informationen siehe die [englische](../en/install.md) oder [koreanische](../ko/install.md) Version.

PocketRisu kann auf vier Arten installiert werden.

- [1. Portable-Paket](#1-portable-paket) — Vorkompilierte Binärdatei. Kein Node.js erforderlich.
- [2. Docker](#2-docker) — Container-Umgebung.
- [3. Installationsskript](#3-installationsskript) — Automatischer Build aus dem Quellcode. Für Linux/macOS-Server.
- [4. Git Clone](#4-git-clone) — Manueller Quellbuild. Für Entwickler / fortgeschrittene Benutzer.


## Systemanforderungen

| Element     | Minimum              | Empfohlen                                  |
| ----------- | -------------------- | ------------------------------------------ |
| **CPU**     | 1 Kern               | 2+ Kerne                                   |
| **RAM**     | 1 GB (nur Ausführen) | 4+ GB (inkl. Build)                        |
| **Disk**    | 1 GB                 | 2+ GB                                      |
| **Node.js** | 22.12+               | (nicht erforderlich für Portable/Docker)   |

Das Portable-Paket und Docker benötigen keinen Build-Schritt und können mit 1 GB RAM laufen. Direkte Builds (Git Clone, Installationsskript) verbrauchen während des Builds viel Speicher; 4 GB oder mehr werden empfohlen.


---

## 1. Portable-Paket

Laden Sie eine vorkompilierte Binärdatei herunter und führen Sie sie aus. Kein Node.js, Docker oder andere Tools erforderlich. Unterstützt Windows, macOS (Apple Silicon) und Linux (x64/ARM).

### Download

Holen Sie die Datei für Ihr OS von der [Releases-Seite](https://github.com/PocketRisu/PocketRisu/releases).

| OS                      | Datei                                     |
| ----------------------- | ----------------------------------------- |
| Windows (x64)           | `PocketRisu-vX.X.X-win-x64.zip`           |
| macOS (Apple Silicon)   | `PocketRisu-vX.X.X-macos-arm64.tar.gz`    |
| Linux (x64)             | `PocketRisu-vX.X.X-linux-x64.tar.gz`      |
| Linux (ARM)             | `PocketRisu-vX.X.X-linux-arm64.tar.gz`    |

### Ausführen

**Windows**

Entpacken Sie die zip und doppelklicken Sie auf `PocketRisu.exe`. Ein Browser öffnet sich automatisch unter `http://localhost:6001`.

**macOS**

```bash
tar -xzf PocketRisu-vX.X.X-macos-arm64.tar.gz
xattr -cr PocketRisu-vX.X.X-macos-arm64
open PocketRisu-vX.X.X-macos-arm64/PocketRisu.app
```

Der `xattr`-Befehl ist ein einmaliger Schritt, um die "Apple kann nicht verifizieren"-Warnung zu umgehen.

**Linux**

```bash
tar -xzf PocketRisu-vX.X.X-linux-*.tar.gz
cd PocketRisu-vX.X.X-linux-*
./start.sh
```

Öffnen Sie `http://localhost:6001` in Ihrem Browser.

### Headless-Server (Ein-Zeilen-Download)

Für Linux/macOS-Server ohne GUI: Neueste Version in einem Befehl herunterladen und ausführen.

**Linux (x64):**

```bash
VERSION=$(curl -s https://api.github.com/repos/PocketRisu/PocketRisu/releases/latest | grep -o '"tag_name":"[^"]*"' | cut -d'"' -f4)
curl -fsSL "https://github.com/PocketRisu/PocketRisu/releases/download/${VERSION}/PocketRisu-${VERSION}-linux-x64.tar.gz" -o pocketrisu.tar.gz
tar -xzf pocketrisu.tar.gz && rm pocketrisu.tar.gz
cd PocketRisu-${VERSION}-linux-x64
./start.sh
```

**Linux (ARM):** Ersetzen Sie `linux-x64` durch `linux-arm64` im obigen Befehl.

**macOS (Apple Silicon):**

```bash
VERSION=$(curl -s https://api.github.com/repos/PocketRisu/PocketRisu/releases/latest | grep -o '"tag_name":"[^"]*"' | cut -d'"' -f4)
curl -fsSL "https://github.com/PocketRisu/PocketRisu/releases/download/${VERSION}/PocketRisu-${VERSION}-macos-arm64.tar.gz" -o pocketrisu.tar.gz
tar -xzf pocketrisu.tar.gz && rm pocketrisu.tar.gz
xattr -cr PocketRisu-${VERSION}-macos-arm64
cd PocketRisu-${VERSION}-macos-arm64
./start.sh
```

### Aktualisieren

Klicken Sie auf "Jetzt aktualisieren" im Update-Popup auf dem Startbildschirm der Web-UI, oder führen Sie das Update-Skript im Installationsordner aus.

- **Windows**: Doppelklick auf `update.bat`
- **macOS / Linux**: `./update.sh`

Daten im `save/`-Ordner bleiben erhalten.


---

## 2. Docker

Läuft auf einem System mit installiertem Docker oder Docker Desktop.

### Docker installieren

- **Windows / macOS**: Installieren Sie [Docker Desktop](https://www.docker.com/products/docker-desktop/).
- **Linux**:
  ```bash
  curl -fsSL https://get.docker.com | sh
  ```

### Ausführen

```bash
curl -L https://raw.githubusercontent.com/PocketRisu/PocketRisu/main/docker-compose.yml -o docker-compose.yml
docker compose up -d
```

Öffnen Sie `http://localhost:6001` in Ihrem Browser.

### Aktualisieren

> **Einmalige Migration beim Hinzufügen des Volumes `risuai-backups`**: Ältere `docker-compose.yml`-Konfigurationen speicherten Server-Backups in der beschreibbaren Schicht des Containers unter `/app/backups`, sodass sie beim Neuerstellen des Containers verloren gehen. Kopieren Sie vorhandene Backups heraus, bevor Sie die aktualisierte `docker-compose.yml` (mit `risuai-backups:/app/backups`) verwenden:
>
> ```bash
> # 1. Vorhandene Backups aus dem alten Container in einen temporären Ordner kopieren
> docker cp risuai-nodeonly:/app/backups ./backups-migration
>
> # 2. docker-compose.yml aktualisieren und den Container mit dem benannten Volume neu erstellen
> curl -L https://raw.githubusercontent.com/PocketRisu/PocketRisu/main/docker-compose.yml -o docker-compose.yml
> docker compose pull && docker compose up -d
>
> # 3. Gesicherte Backups in das neue Volume risuai-backups kopieren
> docker cp ./backups-migration/. risuai-nodeonly:/app/backups/
>
> # 4. Wiederhergestellte Backups prüfen, bevor ./backups-migration gelöscht wird
> docker exec risuai-nodeonly ls -la /app/backups
> ```
>
> Wenn Sie im Container ein benutzerdefiniertes Backup-Verzeichnis konfiguriert haben (gespeichert in `/app/save/__backup_path`), kopieren Sie statt `/app/backups` aus diesem Pfad und binden Sie dafür ein eigenes Volume in `docker-compose.yml` ein. Löschen Sie den temporären Ordner (`./backups-migration`) erst, nachdem Sie in der App (Einstellungen > System > Backups) überprüft haben, dass die wiederhergestellten Backups vorhanden und lesbar sind.

```bash
docker compose pull && docker compose up -d
```

### Datenstandort

Alle Daten (Chats, Charaktere usw.) werden im Docker-Volume `risuai-save` (`/app/save`) und Server-Backups in `risuai-backups` (`/app/backups`) gespeichert. Daten bleiben bei Updates erhalten.

Um öffentliche Nutzungsstatistiken auszublenden und deren Abruf zu stoppen, setzen Sie die Server-Umgebungsvariable `RISU_PUBLIC_STATS_CHECK=false` und starten Sie den Server neu. Die Updateprüfung steuern Sie separat mit `RISU_UPDATE_CHECK`.


---

## 3. Installationsskript

Holt den Quellcode und baut automatisch mit Node.js. Läuft auf Linux/macOS-Servern. Verwenden Sie dies, wenn Sie Updates über `git pull` verwalten möchten.

### Voraussetzungen

Node.js 22.12 oder höher ist erforderlich:

```bash
node --version
# v22.12.0 oder höher
```

Installieren Sie von der [offiziellen Node.js-Website](https://nodejs.org/), falls nicht vorhanden.

### Installieren

```bash
curl -fsSL https://raw.githubusercontent.com/PocketRisu/PocketRisu/main/install.sh | bash
```

Eine Statusmeldung wird angezeigt, wenn die Installation abgeschlossen ist.

> **Vor der Neuinstallation im selben Ordner** den Server stoppen und wichtige Dateien außerhalb des Installationsordners sichern. Das Skript erhält auch Serversicherungen (`risu-backup-<Ziffern>.bin`) an früheren Speicherorten. Wenn der Link `save/risuai.db` über einen Pfad führt, der gelöscht würde, oder ein Sicherungspfad mit neuen Programmdateien kollidiert, stoppt die Installation vor dem Verschieben der Dateien. Prüfen Sie die angezeigten Pfade, verschieben Sie die betroffenen Daten an einen sicheren Ort und passen Sie den Link oder den Sicherungspfad an.

### Server starten

```bash
cd ~/pocketrisu
pnpm runserver
```

Öffnen Sie `http://localhost:6001` in Ihrem Browser.

### Aktualisieren

```bash
cd ~/pocketrisu
./update.sh
```

> **Einmaliger Hinweis für v1.5.x → v1.6.0**: Wenn Sie während der Risuai-NodeOnly-Ära (v1.5.x oder früher) über `install.sh` installiert haben, ersetzen Sie `update.sh` einmal mit der neuen Version vor Ihrem ersten v1.6.0-Update. (Das Repository wurde in PocketRisu umbenannt, und das alte `update.sh` kann das neue Quellverzeichnis nicht finden.)
>
> ```bash
> curl -fsSL https://raw.githubusercontent.com/PocketRisu/PocketRisu/main/update.sh -o update.sh && chmod +x update.sh
> ./update.sh
> ```
>
> Nachfolgende Updates laufen wie gewohnt mit `./update.sh`.


---

## 4. Git Clone

Manuelles Klonen und Bauen des Quellcodes. Für Entwickler, die Code ändern oder debuggen müssen.

```bash
git clone https://github.com/PocketRisu/PocketRisu.git
cd PocketRisu
pnpm install
pnpm build
pnpm runserver
```

Öffnen Sie `http://localhost:6001` in Ihrem Browser.

### Aktualisieren

```bash
git pull
pnpm install
pnpm build
# Server neu starten
pnpm runserver
```


---

← [Zurück zur README](../../i18n/README.de.md)
