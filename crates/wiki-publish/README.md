# wiki-publish

Pushes the wiki's new commits to its GitHub repository (#58). The wiki generator (`llm-wiki`)
commits but never pushes; `wiki-publish` is the only writer to the remote, and it uses a
deploy key that can do nothing else.

## Use

Run it right after each generator run, in the same schedule:

```bash
llm-wiki run --wiki /srv/wiki --input batch.jsonl && \
  WIKI_DEPLOY_KEY=/srv/keys/wiki_deploy wiki-publish --wiki /srv/wiki
```

| Exit | Meaning |
|---|---|
| 0 | Pushed, nothing to push, generator still running (skipped), or remote ahead (warned) |
| 1 | Error (network, auth, not a git folder). The next run tries again |
| 2 | Local and remote diverged. Nothing pushed; a person must merge |

## Behavior

- Skips while `<wiki>/.llm-wiki/run.lock` exists, so a half-finished generator run is never
  pushed.
- Compares the local branch with `<remote>/<branch>` after a fetch. Pushes only when the wiki
  folder is ahead and the remote has nothing new. Never `--force`.
- The first run pushes when the remote branch does not exist yet.
- With `WIKI_DEPLOY_KEY`, git uses only that SSH key (`IdentitiesOnly=yes`).
- Logs commit counts only, never file names or wiki text.

## One-time setup (people)

1. Create the wiki repository in the organization (e.g. `cookie-wiki`). Members get **read**
   access only. They read it on GitHub or open the clone in Obsidian.
2. Generate an SSH key pair on the server. Add the public key to the repository as a **deploy
   key with write access**. No person or other bot gets write access.
3. Protect the default branch: block force pushes and deletion. Allow pushes from the deploy key.
4. In the server's wiki folder: `git remote add origin git@github.com:<org>/cookie-wiki.git`.

## Deleted source text in history

A wiki edit that removes text from deleted source messages still leaves that text in older
commits. When it must be gone for good (personal data, secrets):
1. Stop the generator and `wiki-publish`.
2. Rewrite history in the server's wiki folder (`git filter-repo --replace-text <file>` or
   `--path <note> --invert-paths`).
3. A repository admin lifts force-push protection, force-pushes once, and restores it.
4. Ask GitHub Support to purge cached views if the text was sensitive.
5. Members re-clone; old clones still hold the text.

## Test

```bash
cargo test -p wiki-publish
```

Tests cover the push plan and arguments. The git behavior (first push, up to date, new commits,
lock skip, remote ahead, diverged) was checked once with a local bare repository.
