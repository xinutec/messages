# messages web viewer (Android)

The `messages.xinutec.org` archive viewer presented as a native-feeling app: a
single full-screen WebView, no address bar, no tabs, a home-screen icon. It
avoids browser chrome while showing the UI exactly as designed (the system WebView
is Chromium, so it renders like Chrome).

The site is private (VPN only) and behind a login. The WebView keeps the session
cookie, so sign-in is once. The app needs `INTERNET` (the VPN is set up at the
OS/network level, not by this app) and `POST_NOTIFICATIONS`.

## What it does

The WebView itself (in-app navigation, Back through the SPA history, reopening
on the last page, insets and system-bar colour from the page's theme) is the
fleet's shared `WebShellActivity`, in `ui-harness/android`, which must be checked
out beside this repo. `MainActivity` adds what is this app's own:

- the URL, `https://messages.xinutec.org/` (`MainActivity.MESSAGES_URL`), and the
  Nextcloud host the login passes through; other links open in the browser;
- a way up out of a conversation reached by a cold launch, which has no in-app
  history for Back to walk.
- new-message notifications: `NewMessagesWorker` asks `/api/notifications` hourly,
  with the WebView's session cookie, and shows one notification per conversation;
  tapping one opens it. Which messages count is the web app's Notifications page.
  A lapsed session is said once, as a notification, rather than going quiet.

Runs on any Android 8+ (minSdk 26) device. Must be on the VPN to reach the host.

## Build & install

No toolchain lives in this repo — it borrows the recall project's `android` nix
dev shell (JDK 17 + Android SDK; the Gradle wrapper pins Gradle):

```sh
cd android
nix develop ~/Code/recall#android --command ./gradlew :app:assembleDebug
# → app/build/outputs/apk/debug/app-debug.apk
```

The Pixel 9 gets the committed build from xinutec-infra's android plan
(`plan-run android-pixel9 --apply`), on the phone that reports the model `Pixel 9`
and no other.

The APK is signed with the auto-generated debug key — fine for sideloading, the
only distribution path.

## Layout

```
android/
├── app/
│   ├── build.gradle.kts                          # android app module, no Compose/AppCompat
│   └── src/main/
│       ├── AndroidManifest.xml                   # INTERNET; single launcher activity
│       ├── kotlin/org/xinutec/messages/MainActivity.kt  # URL, allowed hosts, up out of a thread
│       └── res/                                  # launcher icon (blue chat bubble), theme, strings
├── build.gradle.kts · settings.gradle.kts · gradle/   # project scaffolding
└── gradlew                                       # borrows ~/Code/recall#android for the SDK
```
