-- Run from the directory containing the CSV from the purchasing example.
-- The CSV has one row per supplier. Compute shares after applying the buyer's filters.
SELECT Supplier, Lines, Cents,
       round(100.0 * Cents / nullif(sum(Cents) OVER (), 0), 2) AS share_percent
FROM read_csv('spend.csv', columns = {
    'Supplier': 'VARCHAR', 'Lines': 'BIGINT', 'Cents': 'BIGINT'
}, header = true)
ORDER BY Cents DESC, Supplier;
