---
name: woody-website-login
description: Use before you open a website in Woody's in-app browser (the aionui-browser tools) and whenever a page asks you to sign in. The user saves website accounts in Woody; this skill shows how to find the saved sites and sign in with them without ever seeing a password.
---

# Website accounts in the in-app browser

The user keeps the accounts of the websites they work with (intranet systems, task and ticket platforms, test pages) in Woody under Settings → Website accounts (设置 → 网站账户). The in-app browser tools come with three tools for them. None of them returns a username or a password, and you never need one.

| Tool | What it does |
|---|---|
| `list_saved_sites` | The sites with a saved account: a name and the address to open. |
| `saved_login_status` | Whether the page open now belongs to a saved site, and how the last automatic sign-in on it went. |
| `login_with_saved_account` | Woody fills the saved account into the login form of the page open now and submits it. |

## Opening a site

1. Know the address. When the user gives one, use it. When they name a system instead ("OA", "the ticket system", "Plane", a project's site) or the task needs a site they did not give, call `list_saved_sites` and take the entry whose name or address matches. Never guess an address. When several entries match, ask the user which one.
2. Open it with `navigate_page`, then `take_snapshot`.

## Signing in

3. Sign-ins are kept between conversations, so look at the snapshot first: when the page already shows the signed-in content, go on with the task.
4. Woody signs in by itself when a page of a saved site shows its login form. When the snapshot still shows a login form, or the site sent you to one, call `login_with_saved_account`, then take a new snapshot. For a login in two steps (the username first, the password on the next page) Woody also fills the second step; wait for it with `wait_for` or a new snapshot.
5. When the tool says Woody could not sign in (no account saved, a captcha or verification code, automatic sign-in switched off, the accounts locked), tell the user in one sentence what it said and ask them to finish signing in in the in-app browser. Go on when they say it is done.

## When the browser does not open

The in-app browser opens beside a conversation or team page. When a browser tool answers that it could not connect to Chrome, or that the in-app browser is not attached, the user is on another page of Woody (a scheduled task runs in the background, for example). Do not retry in a loop: say in your result that the page could not be opened and that it works once the user opens this conversation, and finish the parts of the task that need no browser.

## Rules

- Never type a username or a password into a page yourself (`fill`, `fill_form`, `press_key`), never ask the user for a password in the chat, and never write one into a file or a message.
- Use a saved account only on the site it was saved for. Do not create accounts, change or reset passwords, or change account settings unless the user asks for exactly that.
- When `list_saved_sites` has no matching site, open the address the user gives you or ask for it; the user can import accounts under Settings → Website accounts.
