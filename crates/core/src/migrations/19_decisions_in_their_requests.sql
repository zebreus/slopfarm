-- The judge's decisions were requests of their own, which the attempt whose answer each
-- judged named by the decision's ID. They become attempts of the request that the judged
-- attempt belongs to, numbered after the request's own, in the order of the attempts they
-- judged, and name that attempt in `judges`. The request's cost and charge count theirs.
ALTER TABLE attempts ADD COLUMN judges INTEGER;
CREATE TEMP TABLE judged AS
SELECT a.request, a.n AS judges, d.id AS decision,
    (SELECT r.attempts FROM requests r WHERE r.id = a.request) + coalesce((
        SELECT sum(e.attempts) FROM attempts b JOIN requests e ON e.response_id = b.decision
        WHERE b.request = a.request AND b.n < a.n AND e.client IS NULL AND e.endpoint = '/systemone'
    ), 0) AS offset
FROM attempts a JOIN requests d ON d.response_id = a.decision
WHERE d.client IS NULL AND d.endpoint = '/systemone';
INSERT INTO attempts (request, n, provider, model, effort, status, error, duration_ms, cost, charged, code, judges)
SELECT j.request, j.offset + a.n, a.provider, a.model, a.effort, a.status, a.error, a.duration_ms, a.cost,
    a.charged, a.code, j.judges
FROM attempts a JOIN judged j ON a.request = j.decision;
UPDATE bodies SET
    attempt = attempt + (SELECT j.offset FROM judged j WHERE j.decision = bodies.request),
    request = (SELECT j.request FROM judged j WHERE j.decision = bodies.request)
WHERE attempt > 0 AND request IN (SELECT decision FROM judged);
-- What the judge sent and got goes; the attempts keep what went over the wire.
DELETE FROM bodies WHERE request IN (SELECT decision FROM judged);
DELETE FROM attempts WHERE request IN (SELECT decision FROM judged);
UPDATE requests SET
    cost = (SELECT sum(a.cost) FROM attempts a WHERE a.request = requests.id),
    charged = (SELECT sum(a.charged) FROM attempts a WHERE a.request = requests.id)
WHERE id IN (SELECT request FROM judged);
DELETE FROM requests WHERE id IN (SELECT decision FROM judged);
DROP TABLE judged;
ALTER TABLE attempts DROP COLUMN decision;
