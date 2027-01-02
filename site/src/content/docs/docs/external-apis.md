---
title: External APIs
description: Agents call services like ElevenLabs or OpenAI through AgentFlow, which keeps the keys and logs every call.
---

Some work needs a service that takes a key: speech, images, sound effects. AgentFlow keeps the
key and makes the call for the agent, so no agent ever gets one, and every call is in the Log.

## Adding one

**Settings › External APIs › Add an API.** For a known service (ElevenLabs, OpenAI, Anthropic,
Freesound) put in the key and, if you like, your rules. Any other service works the same, without
an update of AgentFlow: type in its address and how it takes its key, from its docs.

| The key goes in | For a service that says |
| --- | --- |
| a header of its own | `xi-api-key: <key>` |
| Authorization: Bearer | `Authorization: Bearer <key>` |
| the address | `?token=<key>` |

The key is stored encrypted and can't be shown again, only replaced. It's sent only to the
address you gave, and never along a redirect.

**No project can use it yet.** Tick it in each project's own Settings. An agent can also ask for
one, saying why; you get a notification and answer with Allow or Don't allow.

For each service you can set:

- **What it's for, and your rules.** Agents read it before they call.
- **Calls a day for each project.** Above it, calls are refused until the next day (00:00 UTC).
- **Allowed paths**, one per line, with a `*` at the end for everything below: `/v1/text-to-speech/*`.

## Calling one

An agent uses AgentFlow's address in place of the service's, with its own AgentFlow token:

```sh
flow api                                  # which ones, how, and the rules
flow api ask elevenlabs "Narration for the first video"
flow api call elevenlabs /v1/voices
flow api call elevenlabs /v1/text-to-speech/<voice> -d @line.json -o line.mp3
```

In code, give the service's library AgentFlow's address and the project's token:

```python
client = OpenAI(base_url="https://flow.example.com/ext/openai/v1", api_key=token)
```

The method, query, body and answer go through as they are. If the service sends its key back in an
answer, it's covered with `*`. A call may send up to 50 MB.

When AgentFlow itself refuses a call, nothing is sent, and the answer has the header
`x-agentflow-refused` and says why: `403` the project may not use the service or the path, `404`
there's no such service, `429` the day's calls are used up, `502` the service can't be reached.

## The Log

Every call is in the Log under **External APIs**: the project, method and path, the result, how
long it took and how much went back and forth. What was sent, the answer and the key are not kept.

## What it doesn't do

- It can't stop an agent from calling a service with a key it got somewhere else.
- Services that sign each request (AWS) or need a sign-in in the browser (OAuth) don't work yet.
