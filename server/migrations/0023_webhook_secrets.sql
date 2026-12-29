-- Optional signing secret of a webhook (ticket #36). When set, every post to
-- the webhook's address must carry a matching X-Hub-Signature-256. It has to
-- be stored as is: verifying an HMAC needs the secret itself.
ALTER TABLE webhooks ADD COLUMN secret TEXT;
