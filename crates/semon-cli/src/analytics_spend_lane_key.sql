, CASE WHEN dt = CAST($8 AS VARCHAR) AND epoch_ms(attributed_at) >= epoch_ms(today)
       AND (NOT is_turn OR harness_key = 'antigravity')
  THEN struct_pack(machine := machine_key, session_id := session_uid, harness := harness_key,
        native_id := CASE WHEN NOT is_turn AND harness_key = 'codex' THEN native_session_id END,
        thread := thread_id, repo := repo_key, turn := is_turn)
  END AS lane_key
