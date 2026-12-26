# Changelog

## 0.2.0

- A campaign event waits for the events it depends on, and is missed if one is.
- Fired and missed are final and reported once. `Engine::outcome` tells which.
- A delay now moves an event later, not earlier, and `tick` applies it.
- Changes are made in one database transaction, so none are lost when two
  processes write at once.
- Custom event kinds load as they were saved.
- Events that can never fire, and times out of range, are refused.
- New error `TMinusError::Closed`.
- Campaign steps added from the CLI need no confirmations, so they can fire.
