select '10:00'::text::moment as scalar, array['10:00'::text::moment] as built, array[now()::moment] as clock, array['10:00'::moment] as literals, moment '10:00' as typed
