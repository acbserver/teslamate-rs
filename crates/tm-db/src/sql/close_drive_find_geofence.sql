SELECT g.id
FROM public.positions p
JOIN public.geofences g
  ON g.radius > 0
 AND g.latitude IS NOT NULL
 AND g.longitude IS NOT NULL
CROSS JOIN LATERAL (
  SELECT
    public.ll_to_earth(g.latitude::float8, g.longitude::float8) AS center,
    public.ll_to_earth(p.latitude::float8, p.longitude::float8) AS pt
) coords
CROSS JOIN LATERAL (
  SELECT public.earth_distance(coords.center, coords.pt) AS dist
) d
WHERE p.id = $1
  AND p.latitude IS NOT NULL
  AND p.longitude IS NOT NULL
  AND public.earth_box(coords.center, g.radius::float8) @> coords.pt
  AND d.dist < g.radius::float8
ORDER BY d.dist ASC
LIMIT 1
