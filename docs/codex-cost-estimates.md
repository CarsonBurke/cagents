# Cost estimates

Two places estimate what use would cost at API prices: the footer of a native Codex chat, and the usage report (`cagents usage`).

## Codex chats

Codex reports token counts rather than a monetary cost. The native chat footer displays an API-equivalent text token estimate for supported models. This is not a ChatGPT subscription charge or an invoice. Provider-reported costs take precedence.

The estimator records cumulative token increments using the model and service tier confirmed for each turn. Cached reads and cache writes are portions of input, not additional tokens; reasoning output is already included in output. Repeated and late cumulative notifications cannot charge an earlier request twice. Long-context pricing uses the request's input count, not the conversation's cumulative input.

When a resumed thread, missed notification, unknown rate, or revised cache classification prevents complete accounting, the estimate is partial, and the footer's tooltip says so. It does not apply the current model's rate to unseen historical requests. A cache-only correction retains the approximate amount and counts it as partial instead of silently claiming complete accounting. Tool fees and regional premiums are excluded.

## The usage report

The report counts every response in the records agents keep on the computer, for chats, terminal sessions and their helpers. It keeps two amounts apart:

- **Reported cost** is what a provider said a turn or a response cost. It covers the responses made in that turn, which are then not estimated. A turn's cost goes to the moment it ended.
- **Estimated at API prices** is what the other responses would cost at the prices below. On a subscription nobody is charged this.

A response's **share of use** weighs its tokens by the same prices, whoever pays and however, so that agents and models can be added up: a token read from the cache counts for less than one written, and a small model's for less than a large one's. A model or service tier without a known price has no share and no cost. The report names it and gives its tokens.

Codex copies a thread's records into a fork, and into many helpers, with new times. Records written within a second of the one before, from the start of such a file, are that copy and aren't counted again.

The counts are stored without amounts, so a corrected or added price applies to what was recorded before it. Prices that changed are not kept, so older use is estimated at today's.

Where a provider reports how full a weekly limit is, the report says which projects or models filled it only if the work on this computer explains it. The rule is in `usage/split.rs` of `cagents-conversation-history`: rises of the limit are taken together until they come to at least 2% of it, and at least five such rises are needed. Their usual size for the work done is the median. What that predicts may miss at most half of all that was used; otherwise the limit is shown whole, and the report says it can't tell.

## Pricing sources

Rates were checked on **2026-12-22** against these primary sources:

- [OpenAI API pricing](https://developers.openai.com/api/docs/pricing): standard, faster and slower service tiers for every model in the table, including GPT-6.3 Astra, GPT-6.2 Astra and Sol, GPT-6.1 Terra, and GPT-5.3 Codex. Fast mode is the current name for Priority processing.
- [Prompt caching](https://developers.openai.com/api/docs/guides/prompt-caching): input consists of ordinary, cached-read, and cache-write categories; GPT-5.6 and later cache writes cost 1.25 times ordinary input, or 2.5 times it when kept for 12 hours. Codex does not say how long a write is kept, so its writes are estimated at the lower price.
- [GPT-6 Sol](https://developers.openai.com/api/docs/models/gpt-6-sol), [GPT-6.1 Sol](https://developers.openai.com/api/docs/models/gpt-6.1-sol), and [GPT-6 Luna](https://developers.openai.com/api/docs/models/gpt-6-luna): model rates and tariffs above 272,000 request input tokens.
- [GPT-5.6 Sol](https://developers.openai.com/api/docs/models/gpt-5.6-sol), [Terra](https://developers.openai.com/api/docs/models/gpt-5.6-terra), and [Luna](https://developers.openai.com/api/docs/models/gpt-5.6-luna): previous-generation rates, cache writes, and long-context tariffs. The `gpt-5.6` alias maps to Sol.
- [GPT-5.5](https://developers.openai.com/api/docs/models/gpt-5.5), [GPT-5.4](https://developers.openai.com/api/docs/models/gpt-5.4), [GPT-5.4 Mini](https://developers.openai.com/api/docs/models/gpt-5.4-mini), and [GPT-5.4 Nano](https://developers.openai.com/api/docs/models/gpt-5.4-nano): older model rates and applicable long-context rules. GPT-5.4 and GPT-5.5 have no published Fast price for requests above 272,000 input tokens, so those get no estimate.
- [Claude pricing](https://platform.claude.com/docs/en/about-claude/pricing): every Claude model, cache writes kept for five minutes (1.25 times ordinary input) and for an hour (twice), cache reads, Fast mode, and Claude Haiku 5.5's higher price for prompts above 100,000 tokens.

OpenAI's rates are maintained in `src/chat/pricing/tracker.rs` and Claude's in `src/chat/pricing/responses.rs`; new model names and unknown service tiers do not receive guessed fallback prices. When prices change, refresh the tables, the date above and `RATES_CHECKED` in `src/chat/pricing.rs`, which the chat footer's tooltip shows. GPT-5.6 Sol's promotional price has ended, so the table has its regular one.

Ultrafast on GPT-6.2 Astra and Sol gets no estimate: its published price is a promotion that ends on February 28, 2027, and the table keeps no dates. Flex gets none on GPT-6.3 Astra, GPT-6.2 Astra and GPT-6.2 Sol, which don't support it.
