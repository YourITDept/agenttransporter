# AgentTransporter

Start an AI agent on one computer, stop it there, and carry on with it on another: same files, same memory, same conversation.

AgentTransporter runs [Claude Code](https://code.claude.com) or [Codex](https://github.com/openai/codex) and saves everything that makes up the agent
to an S3 bucket of yours, every few seconds. To bring an agent to a computer, you need its name and your bucket. Nothing has to be copied.

- **It moves.** From a laptop to a server, from Docker to a direct install, and back.
- **It keeps running when you leave.** Close the window and connect again later, from a terminal or a browser.
- **It forgets nothing.** Every version of every file is kept. You can look at an earlier one, bring it back, or take the whole agent back in time.
- **It runs only once.** While an agent runs on one computer, all others refuse to start it.
- **One program,** written in Rust. No server of ours, no account with us, and nothing is sent to us.

This is an early version. Expect rough edges, and keep a copy of what you cannot lose.

![Two computers, each with a running agent that uses only its own folder in one S3 bucket](diagram.svg)

## What you need

1. **One S3 bucket,** from anywhere. See [The bucket](#the-bucket).
2. **An account or API key** for Claude, or for Codex.
3. **A computer:** Linux for the direct install, or anything that runs Docker.

## Install on Linux

For you only: no root, no `sudo`, no Docker. It works on Intel, AMD and ARM, on Ubuntu 22.04, Debian 12, Fedora, RHEL 9 and newer.

```bash
curl -fsSL https://github.com/YourITDept/agenttransporter/releases/latest/download/install.sh | sh
```

This puts the program in `~/.local`. If you like to look at a script before it runs, [here it is](install.sh). It checks the download against its checksum.

**Or with Homebrew,** also one in your own home folder. It asks for a C compiler on the computer, such as the package `build-essential` or `gcc`:

```bash
brew tap YourITDept/agenttransporter https://github.com/YourITDept/agenttransporter
brew install YourITDept/agenttransporter/agenttransporter
```

### Tools for your agents (optional)

In the direct install, an agent works with the programs that your computer has, such as `git`, `python3` or `rg`. **Skip this if they are there already,** from your
system or from a Homebrew that all users share: `brew --version` shows whether you have one.

If not, you can set up [Homebrew](https://brew.sh) for your account only, without root. The computer needs `git` and `curl`.

1. Put it in your home folder, and on your path:

   ```bash
   git clone --depth 1 https://github.com/Homebrew/brew ~/.linuxbrew/Homebrew
   mkdir -p ~/.linuxbrew/bin
   ln -sfn ../Homebrew/bin/brew ~/.linuxbrew/bin/brew
   echo 'eval "$(~/.linuxbrew/bin/brew shellenv bash)"' >> ~/.bashrc
   ```

2. Open a new terminal, and install what your agents need:

   ```bash
   brew install git jq ripgrep python
   ```

- **Your agents can use these tools, but not install more.** You do that, and they find new ones at once. In Docker the agent has a Homebrew of its own, and installs its tools itself.
- **With a long account name** (more than 9 letters), or for a package that is not ready-made, Homebrew compiles, and needs a C compiler from your system.
- **Homebrew itself recommends `/home/linuxbrew`,** which its own installer sets up with `sudo`. That one works just as well here.

## Your first agent

```bash
agenttransporter
```

The first time, it asks for:

1. **The storage:** the address of your S3 service (or `aws`), the region, the bucket and its key. It tries them before it keeps them.
2. **The agent:** it lists the agents in your storage, each with its status. Type the number of one, or a name for a new one. For a new one it asks whether that runs Claude Code or Codex, and,
   if you like, its project and role.
3. **What the agent itself asks:** how it should look, your sign-in, and whether it may work in its folder. It is a new folder, so say yes.

It also downloads Claude Code or Codex from its maker, once, and checks it. That can take a minute. In Docker, it begins while you type.

Then work with it as always. **Ctrl+g and then d** leaves it running. `agenttransporter my-agent` brings you back, and `agenttransporter` shows the list again.

## Move it to another computer

On the computer where it runs:

```bash
agenttransporter stop my-agent
```

On the other one, install AgentTransporter, and then:

```bash
agenttransporter my-agent
```

Give it the same bucket. The agent comes back with its files, its memory and its conversation. Each computer asks once for the storage and for your
sign-in, because keys and logins are never saved in the bucket. Claude also asks again whether it may work in its folder.

If you forget to stop it first, the other computer says where it still runs, and does nothing. The list shows that too, under Status and Where. If the first computer is gone, wait about a minute and try again.

## Use it

| To... | Run |
| --- | --- |
| Start an agent, or connect to it again | `agenttransporter my-agent` |
| Leave it running | Ctrl+g, then d |
| Stop it, after a last save | `agenttransporter stop my-agent` |
| See all agents, and where they run | `agenttransporter agents` |
| Start one with Codex | `agenttransporter my-codex --agent codex` |
| Use it in a browser on this computer too | `agenttransporter my-agent --web`, while it is stopped |
| Use it from the Claude app too | `agenttransporter my-agent --remote-control`, while it is stopped |
| Let it work in a folder of yours | `agenttransporter my-agent --allow ~/projects/garden`, while it is stopped |
| See its saves | `agenttransporter history my-agent` |
| Go back to an earlier moment | `agenttransporter my-agent --at "2026-12-24 14:15"`, while it is stopped |
| Copy its files out | `agenttransporter export my-agent some-empty-folder` |
| Look at its files, and at what it changed | The "Files" tab: click it, or Ctrl+g, t and 2. F1 shows the keys |
| Bring back an earlier version of a file | `b` on the file in the "Files" tab |
| Change its name or details | `agenttransporter edit my-agent --name "Garden helper"` |
| Give the storage's address and keys again | `agenttransporter setup` |

`agenttransporter --help` has the rest.

**From a script,** while the agent runs. The answers are JSON:

```bash
agenttransporter in my-agent send --wait "Which files are here?"
agenttransporter in my-agent status
```

## The bucket

One bucket holds all your agents. Any S3 service will do if it knows conditional writes, which keep an agent from running twice. AgentTransporter
checks this at the first start, and says so if yours does not.

- **AWS S3.** Make a bucket and an access key for it. When you are asked for the address, answer `aws`.
- **Another provider,** if it is compatible with S3.
- **Your own.** We use and recommend [RustFS](https://github.com/rustfs/rustfs), which is open source. Its [documentation](https://docs.rustfs.com) shows how to install it.

You can also use a folder in a bucket: give `my-bucket/agents` as the name. A key needs only these rights, here as a policy for AWS:

```json
{
  "Version": "2012-10-17",
  "Statement": [
    { "Effect": "Allow", "Action": "s3:ListBucket", "Resource": "arn:aws:s3:::my-bucket" },
    { "Effect": "Allow", "Action": ["s3:GetObject", "s3:PutObject"], "Resource": "arn:aws:s3:::my-bucket/*" },
    { "Effect": "Allow", "Action": "s3:DeleteObject", "Resource": "arn:aws:s3:::my-bucket/init-check/*" }
  ]
}
```

For a computer without a person, put the settings in a file and run `agenttransporter setup FILE`:

```
S3_ENDPOINT=https://s3.example.com
S3_REGION=us-east-1
S3_BUCKET=my-bucket
S3_ACCESS_KEY_ID=...
S3_SECRET_ACCESS_KEY=...
```

Leave out `S3_ENDPOINT` for AWS. In the bucket, `agents/ID/` has all of one agent, and `catalog/` is the list. To delete an agent for good,
delete its folder and `catalog/ID.json`.

## In Docker

For a Mac, Windows, or a server where you prefer containers. You need [Docker](https://docs.docker.com/get-started/get-docker/) with Compose 2.24 or newer.

```bash
curl -fLO https://github.com/YourITDept/agenttransporter/releases/latest/download/docker-compose.yml
docker compose -f docker-compose.yml up -d
docker exec -it my-agent agenttransporter
```

The last line asks the same questions as above, and later connects you again. `docker compose -f docker-compose.yml down` stops the agent after a last save.

- **Another name, or more agents:** copy [Environment-example.txt](docker/Environment-example.txt), for example as `Environment-garden.txt`, and change the name in it.
  Then name both files in every command, so that it is never about another agent:

  ```bash
  docker compose -f docker-compose.yml --env-file Environment-garden.txt up -d
  docker exec -it garden agenttransporter
  docker compose -f docker-compose.yml --env-file Environment-garden.txt down
  ```

- **More tools for the agent:** see [below](#a-sandbox-with-tools).
- **Your own image:** change the [Dockerfile](docker/Dockerfile), also its base, and `docker build -t my-agenttransporter docker`. Then put that name in
  your copy of the environment file. The Dockerfile installs AgentTransporter from a release of this repository.
- **Commands** such as `status` and `send` are `docker exec my-agent agenttransporter status` here.

The image is [youritdepartment/agenttransporter](https://hub.docker.com/r/youritdepartment/agenttransporter). Claude Code and Codex are not in it, because Claude Code's license
does not let us hand it out. The first start downloads Claude Code from its maker, and Codex when you choose it. Their makers' own terms apply.

### A sandbox with tools

The container is a closed place for the agent to work in, and there the agent gets the tools it needs itself. The system is read-only, also for root. What changes is
outside the container, in volumes or on a disk that you attach:

| Place | What is there | Who can change it | How long it stays |
| --- | --- | --- | --- |
| `/space` | The agent's files, memory and conversation | The agent | Saved to your bucket. Moves with the agent |
| `/home` | The agent's home and its own [Homebrew](https://brew.sh) | The agent | On this computer. Only the list of tools moves with the agent |
| The keys and logins | What AgentTransporter needs itself | Only AgentTransporter | On this computer |
| `/tmp` | Scratch files | The agent | Until the container stops |

- **Ready at the first start:** Homebrew is in the image as one packed file, with Python, jq, less, unzip and OpenSSH. The first start unpacks it in a few seconds, without the network.
- **The agent installs what it needs,** with `brew install`. It knows that it can. You can do the same: `docker exec -it -u agent my-agent bash`.
- **The tools follow the agent.** Their names are in `/space/Brewfile`. Where the agent starts next, the missing ones are installed in the background.
- **Each agent has its own tools,** so no agent can change what another one runs. That takes about 600 MB for each.
- **On a disk of your own:** set `AGENT_HOME` to a folder, such as `/mnt/agents/my-agent`, in your copy of the environment file. The folder must exist, and may be empty. It must be a Linux disk or
  share that keeps owners.
- **A newer image does not change a Homebrew that is unpacked already.** `brew upgrade` does.

## Good to know

- **What is saved:** the agent's own folder, which is `~/.agenttransporter/agents/NAME/space` or, in Docker, `/space`. It works in `work` there. Folders that you
  add with `--allow` are not saved. Files over 512 MB are not saved either, and `NOT-SAVED.txt` lists them.
- **Databases:** SQLite is copied safely while it is in use. For others, such as PostgreSQL, let the agent write a dump to a file.
- **After a crash,** the next start carries on. What changed on a lost computer in the last few seconds is lost. Commands in the background do not come back.
- **Names** can be anything. Two agents may share one, because each has an ID, which works in place of the name.
- **Saves are not encrypted** by us, and old ones are not deleted. Use the encryption of your S3 service, and look at the size of your bucket now and then.
- **The browser page** answers only on the same computer. Do not publish its port.

### What an agent can reach

- **In the direct install,** a part of Linux named Landlock keeps each agent to its own folder and the folders that you allow. It cannot open your other files, the
  storage's keys, or another agent's files, also when they run at the same time. It has the network, and your computer's programs. Codex runs commands there without asking. This needs Linux 5.19 or newer; without it,
  AgentTransporter does not start an agent unless you add `--no-fence`.
- **That fence is for accidents, not for attacks.** The agent runs as your user, and a program that means harm can find ways to ask your other programs for help.
- **For an agent that you do not trust, use Docker.** There it is another user, on a read-only system, and sees nothing of your computer or of other agents.
- **The key of the bucket** is the same for all agents on a computer. Agents do not see it.

## Update and remove

Run the install line again, or `brew upgrade agenttransporter`. An agent that runs keeps the old version until its next start. In Docker: `docker compose -f docker-compose.yml pull`,
and then the same with `up -d` in place of `pull`. With an environment file of your own, name it there too.

To remove it, stop your agents, and then delete `~/.local/bin/agenttransporter` and `~/.local/share/agenttransporter`, or run `brew uninstall agenttransporter`. Keys, logins and the local copies are in `~/.agenttransporter`. Your agents stay in the bucket.

## Build it yourself

With Docker, and without Rust on your computer. It takes 10 to 30 minutes, and puts the result in `out/`:

```bash
git clone https://github.com/YourITDept/agenttransporter.git
cd agenttransporter
docker build -f build/Dockerfile --output out .
out/bin/agenttransporter --version
```

## Problems and ideas

Please [open an issue](https://github.com/YourITDept/agenttransporter/issues). Everybody can read it, so leave out keys and what your agent works on.

## Thank you

AgentTransporter stands on the work of many people who share theirs. Thank you to all of them.

| Project | What it does here | License |
| --- | --- | --- |
| [Zellij](https://github.com/zellij-org/zellij) | The terminal workspace, built into our program, and its browser page | MIT |
| [Yazi](https://github.com/sxyazi/yazi) | The file explorer in the "Files" tab | MIT |
| [Turso](https://github.com/tursodatabase/turso) | The database with the history of an agent's files | MIT |
| [Rust](https://www.rust-lang.org), [Tokio](https://github.com/tokio-rs/tokio), [object_store](https://github.com/apache/arrow-rs-object-store), [clap](https://github.com/clap-rs/clap), [dav-server](https://github.com/messense/dav-server-rs) | The language, and the libraries that our program uses most | MIT or Apache 2.0 |
| [SQLite](https://sqlite.org), through [rusqlite](https://github.com/rusqlite/rusqlite) | Copies databases that tools have in use | Public domain, MIT |
| [xterm.js](https://github.com/xtermjs/xterm.js) | Shows the terminal in the browser, as part of Zellij | MIT |
| [Iosevka](https://github.com/be5invis/Iosevka) | The font in the browser | SIL Open Font License 1.1 |
| [Nerd Fonts](https://github.com/ryanoasis/nerd-fonts) | The symbols in the browser | MIT |
| [Codex](https://github.com/openai/codex) | One of the two agents, downloaded at the first start | Apache 2.0 |
| [Homebrew](https://github.com/Homebrew/brew), [Debian](https://www.debian.org) | What the image is made of | Several open source licenses |

All Rust libraries, with version, license and source, are in [licenses/rust-libraries.csv](licenses/rust-libraries.csv).
Claude Code, the other agent, is made by Anthropic and is not open source. It is not part of this repository.

AgentTransporter is not made or endorsed by any of these projects or companies.

## License

AgentTransporter is licensed under the [Apache License 2.0](LICENSE). What it uses keeps its own license.

What changed in each version is in [changes/](changes/).
