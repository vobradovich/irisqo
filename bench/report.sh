#!/usr/bin/env bash
# Markdown tables of results/<name>/raw.csv: the median of the runs that passed and [the lowest - the highest];
# `runs passed` counts the ones that failed or did not end, too.
#   report.sh results/<name>                       one set
#   report.sh results/<name> results/<other> ...   side by side, a line a set
set -euo pipefail
rows=$(for dir in "$@"; do sed "s|^|$(basename "$dir"),|" "$dir/raw.csv"; done)
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"
dc up -d --wait postgres
{
  cat <<'SQL'
CREATE TEMP TABLE raw (line serial, set text, scenario text, variant text, size text, rep int, metric text, value numeric);
COPY raw (set, scenario, variant, size, rep, metric, value) FROM STDIN WITH (FORMAT csv);
SQL
  echo "$rows"
  cat <<'SQL'
\.
WITH good AS (
    SELECT DISTINCT set, scenario, variant, size, rep FROM raw WHERE metric = 'ok' AND value = 1
), m AS (
    SELECT set, scenario, variant, size, metric, min(line) AS line,
        trim_scale(percentile_cont(0.5) WITHIN GROUP (ORDER BY value)::numeric) AS median, min(value) AS low, max(value) AS high
    FROM raw JOIN good USING (set, scenario, variant, size, rep)
    WHERE metric NOT IN ('ok', 'started') GROUP BY 1, 2, 3, 4, 5
), ok AS (
    SELECT set, scenario, variant, size, count(DISTINCT good.rep) || ' of ' || count(DISTINCT raw.rep) AS passed
    FROM raw LEFT JOIN good USING (set, scenario, variant, size, rep) GROUP BY 1, 2, 3, 4
), rows AS (
    SELECT m.scenario, m.variant, m.size, min(m.line) AS line,
        format('| %s | %s | %s | %s | %s |', set, variant, size,
            string_agg(CASE WHEN low = high THEN median::text ELSE format('%s [%s - %s]', median, low, high) END, ' | ' ORDER BY m.line),
            (SELECT passed FROM ok WHERE (ok.set, ok.scenario, ok.variant, ok.size) = (m.set, m.scenario, m.variant, m.size))) AS row,
        '| set | variant | size | ' || string_agg(metric, ' | ' ORDER BY m.line) || ' | runs passed |' AS head,
        repeat('|---', count(*)::int + 4) || '|' AS rule
    FROM m GROUP BY m.set, m.scenario, m.variant, m.size
), placed AS (
    SELECT *, min(line) OVER (PARTITION BY scenario) AS of_scenario, min(line) OVER (PARTITION BY scenario, variant, size) AS of_variant
    FROM rows
), headed AS (
    SELECT *, lag(head) OVER w IS DISTINCT FROM head AS new_head, lag(scenario) OVER w IS DISTINCT FROM scenario AS new_scenario
    FROM placed WINDOW w AS (ORDER BY of_scenario, of_variant, line)
)
SELECT CASE WHEN new_scenario THEN E'\n## ' || scenario || E'\n' ELSE '' END
    || CASE WHEN new_scenario OR new_head THEN E'\n' || head || E'\n' || rule || E'\n' ELSE '' END || row
FROM headed ORDER BY of_scenario, of_variant, line;
-- a variant without a run that passed has no numbers above
SELECT E'\nNo run passed: ' || string_agg(format('%s %s %s %s (%s)', set, scenario, variant, size, runs), ', ')
FROM (SELECT set, scenario, variant, size, count(DISTINCT rep) AS runs FROM raw GROUP BY 1, 2, 3, 4
      HAVING count(*) FILTER (WHERE metric = 'ok' AND value = 1) = 0) AS none HAVING count(*) > 0;
SQL
} | sql postgres
