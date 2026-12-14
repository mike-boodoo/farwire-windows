# Changelog

## Unreleased

- CLAP: loading a saved state now tells the host to re-read the parameter values,
  so automation lanes and the host's parameter view no longer go stale after a project
  or preset loads.
- CLAP: corrupt or random saved state is refused instead of crashing the host. Before,
  a bogus length in the state made the plugin try to allocate it and abort.
- Both fixes are in farwire's copy of nih-plug (`vendor/nih_plug`); clap-validator now
  passes every state check.

## 0.1.1

- Typing in the plugin window on Windows: the window now takes keyboard focus when you
  click a text box. Before, many Windows DAWs kept the keystrokes, so you couldn't type
  a relay, name, session name or invite.
- "Paste invite and join" button: copy an invite link or code, click once, and you're in,
  with no typing needed. "Paste" button next to Relay.
- The Join box finds a farwire link inside pasted message text ("join me: farwire://...").
- The host's Copy button for the short code now copies a joinable link
  (`farwire://relay:7447/c/482-913-0571`); before, its text was rejected by the Join box.
- Your name starts as your computer's user name.
- The Relay box shows the relay a joined link set.

## 0.1.0

- First release: shared, owner-attributed channels; meeting-style sessions with invite
  links, short codes and a waiting room; end-to-end encryption; VST3 and CLAP.
