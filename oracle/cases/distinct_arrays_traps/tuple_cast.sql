select json_build_array(m) as built, json_build_array(m.f) as through_domain from moods m join j on j.id = m.id
