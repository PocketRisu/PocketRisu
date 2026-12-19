<p align="center">
  <a href="../en/termux.md">English</a> | <strong>한국어</strong> | <a href="../de/termux.md">Deutsch</a> | <a href="../cn/termux.md">简体中文</a> | <a href="../es/termux.md">Español</a> | <a href="../vi/termux.md">Tiếng Việt</a> | <a href="../zh-Hant/termux.md">繁體中文</a>
</p>

# Termux 설치 가이드

안드로이드 폰에서 Termux를 통해 PocketRisu를 실행하는 방법을 안내합니다. 같은 폰의 브라우저에서 `http://localhost:6001`(Node) 또는 `http://127.0.0.1:16177`(Rust)로 접속하는 사용 패턴이 기본입니다.

- [1. 사전 준비](#1-사전-준비) — Termux + 시스템 요구사항
- [2. 사전 빌드 패키지 설치 (권장)](#2-사전-빌드-패키지-설치-권장) — 소스 빌드 없이 바로 실행
- [3. 소스에서 직접 빌드 (대체 방법)](#3-소스에서-직접-빌드-대체-방법) — 한 줄 명령으로 로컬 빌드
- [4. 실행 및 접속](#4-실행-및-접속) — 폰 브라우저로 사용
- [5. 백그라운드 유지](#5-백그라운드-유지) — 화면 꺼진 상태에서도 서버 유지
- [6. 업데이트](#6-업데이트) — `save/`를 유지한 수동 업데이트
- [7. 제한사항](#7-제한사항) — Termux 환경에서 동작하지 않는 기능


## 시스템 요구사항

| 항목         | 최소           | 권장                          |
| ------------ | -------------- | ----------------------------- |
| **Android**  | 7.0 (API 24)   | 10 이상                       |
| **CPU 아키텍처** | ARM64          | ARM64                         |
| **RAM**      | 1GB (Rust) / 2GB (Node) | 4GB 이상             |
| **여유 공간**  | 500MB (사전 빌드) / 2GB (직접 빌드) | 4GB 이상 |

GitHub Releases에서 Android ARM64용 사전 빌드 패키지를 제공합니다. **Rust 서버 패키지**는 Node.js나 컴파일 과정 없이 바로 실행되며, **Node 포터블 패키지**는 프론트엔드 번들링 없이 첫 실행 시 Termux의 `nodejs-lts`용으로 `better-sqlite3`만 컴파일합니다. 소스에서 직접 빌드할 경우 폰 성능에 따라 **약 10~40분** 소요됩니다.


---

## 1. 사전 준비

### Termux 설치

다음 중 한 곳에서 Termux를 받습니다.

- **F-Droid (권장)**: https://f-droid.org/packages/com.termux/
- **GitHub Releases**: https://github.com/termux/termux-app/releases
- **Google Play**: https://play.google.com/store/apps/details?id=com.termux&hl=ko&pli=1


---

## 2. 사전 빌드 패키지 설치 (권장)

[Releases 페이지](https://github.com/PocketRisu/PocketRisu/releases)에서 Android ARM64용 파일을 받습니다.

| 백엔드 | 파일명 | 요구 사항 |
| ------ | ------ | --------- |
| **Rust 서버 (권장)** | `pocketrisu-server-vX.X.X-android-arm64.tar.gz` | 없음 (Node·빌드 불필요) |
| **Node 서버** | `PocketRisu-vX.X.X-android-arm64.tar.gz` | `nodejs-lts`, `python`, `make`, `clang` (첫 실행 시 `better-sqlite3` 빌드) |

### 옵션 A: Rust 서버 (빌드 불필요)

```bash
tar -xzf pocketrisu-server-vX.X.X-android-arm64.tar.gz
cd pocketrisu-server-vX.X.X-android-arm64
./start.sh
```

실행 후 폰 브라우저에서 `http://127.0.0.1:16177`을 엽니다.

### 옵션 B: Node 포터블 패키지

```bash
pkg install -y nodejs-lts python make clang
tar -xzf PocketRisu-vX.X.X-android-arm64.tar.gz
cd PocketRisu-vX.X.X-android-arm64
./start.sh
```

첫 실행 시 `start.sh`가 `better-sqlite3`를 확인하고 `GYP_DEFINES="android_ndk_path=''"` 설정으로 Termux `nodejs-lts` ABI에 맞게 컴파일합니다. 이후부터는 바로 `http://localhost:6001`로 실행됩니다.

---

## 3. 소스에서 직접 빌드 (대체 방법)

사전 빌드 패키지가 맞지 않는 환경이라면 Termux에서 다음 한 줄을 실행해 직접 빌드할 수 있습니다.

```bash
pkg install -y git && \
  git clone https://github.com/PocketRisu/PocketRisu.git && \
  cd PocketRisu && \
  bash scripts/termux/build.sh
```

이 명령이 자동으로 처리합니다.

1. `git` 설치
2. PocketRisu 소스 다운로드
3. 빌드 의존성 설치 (`nodejs-lts`, `python`, `make`, `clang`, `pnpm` 등)
4. `pnpm install` — JavaScript 의존성 다운로드 및 네이티브 모듈 컴파일
5. `pnpm build` — 프론트엔드 번들링

빌드가 완료되면 다음 메시지가 표시됩니다.

```
Build OK. Start the server with:
  node server/node/server.cjs

Then open this address in the phone's own browser:
  http://localhost:6001
```


---

## 4. 실행 및 접속

소스 빌드를 마친 경우 저장소 디렉터리에서 서버를 실행합니다.

```bash
node server/node/server.cjs
```

서버 부팅 로그가 표시되면 폰의 브라우저(Chrome, Firefox 등)에서 다음 주소를 엽니다.

```
http://localhost:6001
```

PocketRisu UI가 표시되면 정상입니다. `localhost`는 브라우저가 자동으로 secure context로 인정하므로 클립보드, crypto.subtle 등 모든 기능이 동작합니다.

서버 종료: 터미널에서 `Ctrl + C`


---

## 5. 백그라운드 유지

화면이 꺼지거나 다른 앱을 사용하는 동안에도 서버를 유지하려면 슬립 방지를 활성화합니다.

```bash
termux-wake-lock
```

Termux 알림 영역에 wake lock 상태가 표시되며, 폰 화면이 꺼져도 서버 프로세스가 종료되지 않습니다.

해제: `termux-wake-unlock`

> Android가 메모리 부족 상황에서 Termux를 강제 종료할 수 있습니다. 안정적으로 항상 켜두려면 폰의 배터리 최적화 설정에서 Termux를 제외해 두는 것을 권장합니다.


---

## 6. 업데이트

Android/Termux에서는 glibc용 `linux-*` 패키지를 잘못 받지 않도록 앱 내 자동 업데이트와 `scripts/updater.cjs`가 의도적으로 비활성화되어 있습니다.

### 사전 빌드 패키지

1. 실행 중인 서버를 `Ctrl + C`로 종료합니다.
2. `save/` 폴더(및 `backups/`, 커스텀 인레이 폴더를 사용 중이면 해당 폴더)를 백업합니다.
3. 릴리스 페이지의 `SHA256SUMS.txt`로 체크섬을 확인한 새 Android ARM64 압축 파일을 새 폴더에 풉니다.
4. 백업해 둔 `save/`(및 `backups/`)를 새 폴더로 옮긴 뒤 `./start.sh`를 실행합니다.

### 소스 빌드 설치

실행 중인 서버를 `Ctrl + C`로 종료한 뒤 다음을 실행합니다.

```bash
cd ~/PocketRisu && \
  git pull --ff-only && \
  GYP_DEFINES="android_ndk_path=''" pnpm install --frozen-lockfile && \
  NODE_OPTIONS="--max-old-space-size=2048" pnpm build
```

각 단계는 앞 단계가 성공했을 때만 실행됩니다. 오류가 나면 그 자리에서 멈추므로, 소스가 갱신되지 않은 채 이전 버전을 다시 빌드하는 일이 없습니다. 빌드가 끝나면 `node server/node/server.cjs`로 서버를 다시 실행합니다.

- `pnpm install`은 새 버전에서 바뀐 의존성을 반영합니다. 업데이트할 때마다 실행하며, 바뀐 것이 없으면 바로 끝납니다.
- `GYP_DEFINES`는 빌드 스크립트와 같은 Termux용 설정으로, `better-sqlite3` 같은 네이티브 모듈을 다시 컴파일할 때 필요합니다.

### `git pull`이 실패하는 경우

`git pull`이 `Your local changes to the following files would be overwritten by merge` 또는 `Not possible to fast-forward` 오류로 멈췄다면, 다음 명령으로 소스를 최신 버전에 맞춘 뒤 위 업데이트 명령을 다시 실행합니다.

```bash
cd ~/PocketRisu && git fetch origin && git reset --hard origin/main
```

`save/`, `backups/` 폴더는 git이 관리하지 않으므로 채팅, 캐릭터, 설정 데이터는 그대로 남습니다. 대신 소스 파일을 직접 고친 내용(포트 변경, `pnpm add`로 바꾼 의존성 등)은 사라집니다.


---

## 7. 제한사항

설정 → 원격 접속 메뉴의 **Quick Tunnel은 Termux에서 사용할 수 없습니다**. cloudflared 바이너리가 Termux의 DNS·TLS 환경과 호환되지 않습니다.

PocketRisu UI는 Termux 환경을 자동 감지하여 해당 메뉴에 경고를 표시하고 버튼을 숨깁니다.


---

← [PocketRisu README로 돌아가기](../../i18n/README.ko.md)
