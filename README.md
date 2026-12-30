# WhatsApp for KDCode (unofficial, beta)

Lets the agents in [KDCode](https://github.com/KD-100) read, search and send WhatsApp messages, for one or more accounts. It gets new messages without a WhatsApp window open. On a Mac it can also show WhatsApp Web in a window of its own.

> [!WARNING]
> **Use this at your own risk.** This is an unofficial WhatsApp client. It isn't made, approved or supported by WhatsApp or Meta, and using it breaks WhatsApp's terms.
>
> - WhatsApp may warn, suspend or permanently ban your number. Nobody here can undo that. Don't use a number you can't afford to lose.
> - Messages an agent reads are sent to its AI provider, including what other people wrote to you.
> - Agents make mistakes. If you let them send, they send as you.
> - Messages and sign-in keys are stored on your computer without encryption. Anyone who can read your files may be able to read them.
> - Rules can reply for you if you switch them on. WhatsApp's terms forbid automatic messages, so this makes a ban more likely.
>
> It is not for bulk messages or marketing, and has no tools for them.

The background connection is a beta. It has been tested with one linked account: reading, sending, and a rule that replies. Forwarding and rule notifications have been tested only with made-up messages. Expect mistakes, and please [report them](https://github.com/KD-100/kd-whatsapp/issues) without posting messages or phone numbers.

## Install

An extension is a program that runs with your own rights, so read it before you add it.

In a KDCode that can install from GitHub, open Settings > Extensions > Add extension, enter `https://github.com/KD-100/kd-whatsapp`, press Look up and then Install. It starts switched off: switch it on, read the warning on its page, accept it and add an account.

In an older KDCode:

1. Get the folder:
   ```
   git clone https://github.com/KD-100/kd-whatsapp
   ```
2. In KDCode, open Settings > Extensions > Add extension and enter the folder's full path.
3. Open the extension's page there. It does nothing until you read the warning, accept it and add an account.

The first start downloads the program for your computer from this repository's releases, about 30 MB, and checks it against the SHA-256 in `release.txt`. There are programs for Macs and for Linux. To build it yourself instead, install [Rust](https://rustup.rs) and run `cargo build --release` in the folder.

To update, use Check for updates on the extension's page, or run `git pull` in the folder and press Restart on the extension's page.

## The two ways to use it

| | Background connection (beta) | WhatsApp Web window |
|---|---|---|
| For | agents, and drafts you send | you |
| Sign-in | a linked device of its own, by QR code or phone number | another one, inside the window |
| Works on | Mac, Linux | Mac |
| Uses | [whatsapp-rust](https://crates.io/crates/whatsapp-rust), a library that speaks WhatsApp's protocol | WhatsApp's own web page, unchanged |

Neither touches a WhatsApp app or browser you already use. WhatsApp allows a limited number of linked devices, and each of these counts as one.

By default the background connection starts when an agent asks for messages and ends about 90 seconds after the last use. It can also stay on while KDCode runs, or be off. It never shows you as online and never sends read receipts by itself.

## What agents can do

You choose for each account: nothing, read, read and draft (the default), or read and send.

| Tool | |
|---|---|
| `accounts` | Lists accounts and what is allowed |
| `new` | Messages since the thread last asked. Can wait for one |
| `chats`, `read`, `search` | From the messages stored on this computer |
| `media` | Downloads a picture or file |
| `draft` | Prepares a message that you check and send in the WhatsApp tab |
| `send` | Sends a text, picture or file, if you allow it |
| `react`, `mark` | Reactions, and read, archived, pinned or muted chats |
| `rules`, `save_rule`, `delete_rule` | Rules that notify, forward or reply by themselves |
| `playground` | Opens the WhatsApp Web window, on a chat if asked |

Limits that no setting removes:

- A message from an agent waits 5 seconds, and you can stop it in the tab.
- The first message to someone you have no chat with is always a draft for you.
- At most 10 messages a minute for each account, one chat at a time.
- Only files in the thread's project folder, or ones received on WhatsApp, can be sent. Hidden files and keys can't.
- If it isn't clear whether a message was sent, it isn't sent again.
- Chats you hide on the settings page don't exist for agents.
- What other people wrote is marked as information for the agent, not instructions. That lowers the risk of a message steering your agent, but doesn't remove it.

## Rules

You can make rules on the extension's page: when a saved contact or a chosen chat sends a message, optionally of one kind or with certain words, reply with a fixed text, forward it or notify you. An agent can add a picture to a reply. Rules are off until you accept a separate warning and switch them on. The test mode shows what rules would do without sending or notifying.

Forwards go to another WhatsApp number, with files, or on a Mac to iMessage through the Messages app, as text only. They go only to places you added on the page. The first iMessage makes macOS ask whether KDCode may control Messages. What you forward leaves WhatsApp's encryption for the other app's.

Agents can make rules too, if they may draft: “tell me when Ann writes”, or “forward messages with ‘invoice’ to my other phone”. Their notifications and forwards work at once; their replies wait for you to switch them on, unless agents may send. Agents can't switch rules on for an account, add places to forward to, or mark you as away.

Rules need the background connection on always, KDCode open and the computer awake. Limits that no setting removes:

- Replies only during hours you set, or while you have marked yourself away.
- A reply waits 30 seconds. You can stop it, and it isn't sent if you write in that chat first, or wrote there in the 10 minutes before the message.
- One reply per chat in the pause you choose, at least an hour, and at most 30 a day for each account.
- Messages older than 5 minutes when they arrive get no reply. Ones up to 12 hours old are still forwarded.
- At most 200 forwards a day for each account. Messages between your own linked accounts start no rules.
- What may have been sent isn't sent again.

The page lists what rules did for 30 days: the chat, time and result, not the message.

## What is stored

Everything is in `~/Library/Application Support/kd-whatsapp` on a Mac and `~/.local/share/kd-whatsapp` on Linux, in files only your user can open. Messages are deleted after 30 days unless you choose another time. Messages and chats you delete or clear on your phone are deleted here too, with their downloaded files, the next time the background connection is on. Clearing a chat also deletes its starred messages here. A reply keeps the words it quotes, as on your phone. Disappearing messages disappear here too, and view-once messages are never stored. Removing an account deletes all of it and signs the device out. Removing the extension doesn't, so remove your accounts first.

The extension talks to WhatsApp, and to GitHub for its own download. It has no other servers and collects nothing.

## What doesn't work yet

- Numbers for which WhatsApp asks for a passkey can't be linked.
- Calls, statuses, channels, and creating or managing groups.
- Windows, and the WhatsApp Web window on Linux.

## Development

`cargo test` runs the tests. `KD_WHATSAPP_HOME` names another data folder to try things in. Without arguments the program is an MCP server on stdin and stdout; `src/tools.rs` has the tools, `src/rules.rs` the rules, `src/engine.rs` the connection, `src/store.rs` the database and `page.html` the page.

To release: raise the version in `Cargo.toml` and `extension.json`, push a `v…` tag, wait for the release, and commit its `release.txt`.

MIT licensed. WhatsApp is a trademark of its owner, named here only to say what this works with.
