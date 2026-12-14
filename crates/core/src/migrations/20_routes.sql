-- Why a routing model sent each request to the target it tried first, and where a refusal
-- sent it there, the messages of the user left before the conversation gets a pick.
ALTER TABLE requests ADD COLUMN route TEXT;
ALTER TABLE requests ADD COLUMN grace INTEGER;
