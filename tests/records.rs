//! Typed records on every store: the suite in `support/records.rs`, run on SQLite and on
//! PostgreSQL.

#![cfg(all(feature = "records", any(feature = "sqlite", feature = "testing")))]

mod support;

/// Runs each named test of the suite on SQLite, and on PostgreSQL as an ignored test that fails
/// when its server is not set.
macro_rules! on_each_store {
    ($($name:ident),* $(,)?) => {$(
        mod $name {
            #[cfg(feature = "sqlite")]
            #[test]
            fn on_sqlite() {
                crate::support::records::$name(&crate::support::sqlite());
            }

            #[cfg(feature = "testing")]
            #[test]
            #[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
            fn on_postgres() {
                crate::support::records::$name(&crate::support::postgres());
            }
        }
    )*};
}

on_each_store!(
    a_vector_of_a_flattened_field_is_searched,
    the_nearest_are_those_a_plain_computation_finds,
    a_row_with_no_vector_is_near_nothing,
    rows_at_one_distance_come_in_key_order,
    a_key_of_every_kind_names_its_row,
    a_vector_comes_back_with_the_same_bits,
    a_run_time_record_keeps_a_vector,
    a_list_the_column_cannot_keep_is_refused_naming_its_row,
    a_declaration_a_vector_cannot_have_is_usage,
    a_question_a_vector_cannot_answer_is_usage,
    nearest_as_answers_the_columns_named,
    a_stored_vector_that_is_none_is_refused_naming_its_row,
    a_step_adds_a_vector_column,
    a_copy_makes_a_list_a_vector_and_changes_a_length,
    a_copy_of_a_list_that_is_no_vector_names_its_row_and_keeps_every_one,
    an_adopted_table_keeps_vectors_only_when_its_check_says_so,
    tables_named_and_sized_at_run_time_stand_side_by_side,
    a_table_kept_at_another_length_is_lacking_and_a_retired_one_is_gone,
    a_check_changed_by_hand_is_found,
    a_write_finds_what_it_wrote,
    an_open_with_everything_in_place_asks_one_question,
    a_whole_check_costs_the_same_for_any_number_of_tables,
    each_schema_of_a_store_keeps_a_digest_of_its_own,
    a_changed_declaration_at_the_same_version_is_checked_and_refused,
    two_declarations_of_one_version_are_each_checked_after_the_other,
    a_changed_declaration_with_its_step_opens_and_is_then_one_question,
    a_newer_version_is_refused_by_the_one_question,
    a_store_of_an_earlier_build_is_checked_whole_once,
    a_digest_an_earlier_build_left_behind_vouches_for_nothing,
    a_read_only_open_takes_the_digest_and_never_writes_one,
    a_table_changed_by_hand_is_found_by_the_check_and_not_by_an_open,
    a_check_finds_a_unique_under_another_name_and_a_missing_object,
    a_step_that_drops_by_name_has_every_other_schema_checked,
    a_retire_has_every_other_schema_checked,
    a_check_names_a_counter_of_another_version,
    a_held_lock_stops_only_an_open_that_has_something_to_do,
    an_open_that_waited_for_another_looks_again,
    a_copy_drops_every_index_its_from_declares,
    a_copy_still_refuses_an_index_made_by_hand,
    a_unique_held_on_other_columns_under_a_declared_name_is_refused,
    oldest_refuses_a_store_kept_below_it,
    a_read_only_store_only_checks,
    contains_and_suffix_filter_text_by_bytes,
    count_values_counts_the_rows_that_have_a_value,
    rows_of_run_time_width_read_as_values,
    a_dropped_index_is_gone_and_one_still_declared_is_usage,
    replacing_on_an_index_or_unique_step_drops_what_was_made_by_hand,
    every_write_keeps_the_text_and_bounds_indexes_in_step,
    a_key_changed_by_sql_moves_the_row_in_its_indexes,
    a_stored_word_split_again_may_ask_another_question,
    a_copy_into_the_same_name_or_another_keeps_the_indexes,
    words_answer_alike_on_every_store,
    simple_text_skips_rows_outside_a_partial_index,
    a_box_on_the_edge_of_an_area_is_inside,
    random_areas_answer_as_rust_does,
    an_area_holding_every_row_is_estimated_as_its_narrowing,
    random_words_answer_as_rust_does,
    each_declared_index_serves_its_filter,
    a_catalogs_text_and_place_terms_run_on_declared_indexes,
    a_step_adopts_an_identical_index_and_replaces_hand_made_objects,
    adopting_a_database_takes_its_identical_indexes,
    a_missing_index_is_lacking_and_a_retired_table_leaves_nothing,
    a_replacing_step_is_checked_when_built,
    a_catalog_at_scale_searches_by_its_indexes,
    products_floor_least_and_byte_length_answer_alike,
    a_select_answers_typed_expressions,
    grouped_counts_sums_and_averages_answer_alike,
    min_of_a_boolean_is_usage,
    aggregates_match_a_brute_force_over_random_rows,
    min_and_max_of_a_time_spec_compare_seconds_and_nanoseconds_together,
    facet_counts_clusters_and_duplicates_are_each_one_statement,
    a_group_summary_orders_by_an_aggregate_then_its_grouping,
    a_sweep_deletes_old_groups_but_those_held_elsewhere,
    separate_reads_in_one_read_transaction_see_one_snapshot,
    a_grouped_query_composes_like_any_query,
    a_running_sum_reads_and_prunes_within_a_budget,
    a_name_a_store_takes_for_a_column_is_usage,
    a_name_given_is_checked_as_a_column_name_is,
    floor_and_division_past_64_bits_are_errors_on_every_store,
    a_set_operation_answers_by_its_method_chain,
    nested_set_operations_answer_as_rust_does,
    a_search_of_all_any_and_not_terms_is_one_query,
    in_query_compares_with_what_a_query_answers,
    in_query_over_many_rows_is_read_by_the_database,
    not_answers_what_its_filter_does_not_empty_columns_included,
    keyset_pages_visit_every_row_once,
    a_cursor_finer_than_a_timestamp_keeps_its_meaning,
    an_order_sorts_by_expressions_and_places_empty_values,
    distinct_and_typed_cells_read_what_a_query_answers,
    a_query_is_usage_before_anything_is_sent,
    a_trim_removes_exactly_the_oldest_rows,
    a_claim_reads_the_busy_pairs_once,
    a_keyset_cursor_over_an_indexed_order_uses_the_index,
    an_index_on_the_revision_serves_a_page_past_a_cursor,
    an_index_on_the_revision_is_made_by_a_step_adoption_and_a_copy,
    a_unique_and_a_partial_index_may_name_the_revision,
    every_column_type_round_trips,
    a_time_spec_is_kept_to_the_nanosecond_in_two_columns_and_a_key,
    a_time_spec_compares_and_orders_as_its_seconds_then_nanoseconds,
    an_index_on_an_instant_serves_its_comparisons,
    a_timestamp_keeps_microseconds_in_the_store_own_type,
    an_instant_past_9999_is_refused,
    a_filter_finer_than_a_timestamp_keeps_its_meaning,
    the_store_clock_is_an_instant_both_kinds_keep,
    the_store_clock_is_one_instant_per_transaction,
    an_instant_with_one_of_its_two_columns_empty_is_refused,
    a_column_named_as_an_instant_nanoseconds_is_refused,
    an_old_instant_layout_is_schema_lacking_until_a_copy,
    a_copy_converts_nanoseconds_since_1970_into_either_kind,
    a_copy_converts_unix_seconds_into_either_kind,
    a_copy_converts_between_the_two_kinds,
    a_copy_refusing_an_instant_names_its_row_and_value,
    a_refusal_naming_a_row_carries_its_whole_key,
    a_nested_instant_is_kept_whole_flattened_or_not,
    plain_sql_writes_both_kinds_from_the_clock_and_from_parameters,
    add_column_adds_each_column_of_an_instant,
    an_assigned_key_follows_insertion_and_is_never_reused,
    a_copy_keeps_assigned_keys_and_assigns_past_them,
    a_flattened_field_is_a_column_per_field,
    turning_flatten_on_and_off_is_a_copy_step,
    in_select_asks_sql_for_the_values_and_composes,
    a_partial_index_holds_the_rows_its_filter_answers,
    declared_objects_are_made_at_open_and_outlive_a_copy,
    a_nested_field_is_one_bytes_column,
    update_if_with_a_stale_revision_is_a_conflict,
    every_filter_operator_answers_the_same_rows,
    a_filter_naming_an_unknown_column_is_usage_before_anything_is_sent,
    a_table_from_a_run_time_schema_round_trips_values,
    key_columns_the_caller_names_outside_the_record,
    add_column_fills_the_rows_already_there_with_the_default,
    a_copy_step_converts_every_row,
    a_copy_step_that_cannot_convert_a_row_refuses_and_keeps_it,
    a_table_made_by_someone_else_is_checked_and_left_alone,
    a_field_named_revision_is_the_record_own,
    two_schemas_share_a_database_and_step_on_their_own,
    an_existing_database_is_adopted_and_steps_on,
    an_adopted_table_of_other_column_types_is_refused,
    a_files_location_is_not_opened_as_a_database,
    a_write_spans_attached_schemas_atomically,
    attach_brings_a_newer_version_up_and_leaves_the_same_one,
    a_table_of_a_schema_not_attached_is_refused,
    attach_keeps_each_table_with_its_schema,
    sql_runs_in_the_records_transaction,
    a_record_tx_runs_within_a_database_transaction,
    retire_refuses_tables_holding_rows_unless_told,
    retire_drops_tables_bookkeeping_and_counters,
    retire_refuses_a_schema_open_in_this_store,
    retire_leaves_other_schemas_tables_alone,
    delete_where_counts_and_moves_the_revision_once,
    a_copied_table_ends_as_a_made_and_an_adopted_one,
    a_copy_refuses_to_drop_what_the_old_table_held,
    a_name_in_other_case_is_not_another_table,
    retire_never_drops_a_table_counted_for_another_schema_in_other_case,
    a_copy_from_a_name_in_other_case_is_refused,
    a_copy_in_place_can_change_the_letter_case_of_its_own_table,
    a_write_whose_statement_failed_does_not_answer_ok,
    retire_refuses_while_a_table_outside_refers_to_one,
    delete_where_refuses_no_criteria_and_delete_all_empties,
    a_declared_object_changes_only_with_the_version,
    in_select_text_stays_inside_its_parentheses,
    in_select_text_is_held_to_what_its_store_reads_one_way,
    an_assigned_key_field_round_trips_the_record_whole,
    an_assigned_key_field_follows_insertion_and_is_never_reused,
    a_key_given_in_the_field_is_kept_and_assigned_past,
    an_assigned_key_field_is_a_whole_integer_field_of_the_record,
    a_copy_keeps_an_assigned_key_field_and_its_position,
    a_copy_into_an_assigned_key_field_refuses_a_row_keyed_0,
    hold_takes_every_table_in_one_statement,
    require_hold_refuses_every_record_write_without_a_hold,
    hold_comes_first_once_and_covers_every_write,
    a_counter_refuses_a_schema_a_newer_build_migrated,
    update_where_refuses_what_it_cannot_set,
    update_where_sets_columns_from_expressions_and_stamps_the_rows,
    increment_inserts_then_adds,
    take_removes_and_answers_the_rows_it_took,
    counter_of_moves_when_any_table_is_written,
    a_unique_refuses_a_duplicate_and_the_transaction_goes_on,
    a_write_to_a_table_without_a_unique_pays_no_savepoint,
    a_unique_serves_lookups_on_its_columns,
    add_unique_makes_the_constraint_or_refuses_colliding_rows,
    an_identical_unique_is_adopted_and_renamed,
    a_copy_carries_a_unique_the_new_table_declares,
    a_copy_whose_rows_collide_on_a_unique_refuses,
    an_expr_now_sweep_removes_only_what_is_due,
    expr_now_is_the_transaction_clock_for_every_row,
    instant_arithmetic_keeps_nanoseconds_and_refuses_reals,
    take_answers_rows_in_the_order_given,
    hold_itself_refuses_a_schema_a_newer_build_migrated,
    counters_carry_their_schema_version_and_an_older_database_gains_it,
    a_write_beside_a_running_migration_is_refused_or_kept,
    a_migration_beside_a_hold_waits_or_refuses,
    a_held_claim_from_two_connections_has_one_winner,
    now_after_a_hold_wait_is_the_later_instant,
    two_increments_answer_every_number_once,
    two_takes_share_the_mail_and_never_take_one_twice,
    a_held_count_then_insert_keeps_its_cap,
    two_held_elections_have_one_winner,
    a_migration_by_an_earlier_build_is_still_refused,
);

#[test]
fn unique_build_refusals() {
    support::records::unique_build_refusals();
}

/// Runs each named test of the suite on PostgreSQL only: interleavings SQLite's one writer never
/// lets happen, and PostgreSQL's own plans and catalogs.
macro_rules! on_postgres {
    ($($name:ident),* $(,)?) => {$(
        #[cfg(feature = "testing")]
        mod $name {
            #[test]
            #[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
            fn on_postgres() {
                crate::support::records::$name(&crate::support::postgres());
            }
        }
    )*};
}

on_postgres!(
    an_expr_now_comparison_uses_the_column_index,
    a_held_recover_never_wipes_a_lease_handed_over,
    writers_that_hold_what_they_write_never_deadlock,
    a_write_between_a_migrations_alter_and_its_commit_is_refused,
);

/// Runs each named test of the suite on SQLite only: PostgreSQL's columns are typed, so a
/// `BIGINT` never holds a real number, and its `timestamptz` is not an integer.
macro_rules! on_sqlite {
    ($($name:ident),* $(,)?) => {$(
        #[cfg(feature = "sqlite")]
        mod $name {
            #[test]
            fn on_sqlite() {
                crate::support::records::$name(&crate::support::sqlite());
            }
        }
    )*};
}

on_sqlite!(
    vacuum_changes_no_answer_and_no_mapping_id_is_reused,
    a_real_in_an_instant_column_is_refused_outside_a_copy,
    a_table_not_strict_holding_an_instant_is_schema_lacking_until_a_copy,
    an_integer_is_read_as_microseconds_only_with_its_range_check,
    a_sqlite_write_holds_the_lock_from_begin,
    a_sqlite_expr_now_comparison_uses_the_column_index,
);

/// On SQLite one writer holds the database from its first statement, so writers never cross.
#[cfg(feature = "testing")]
mod a_retried_write_leaves_its_sql_done_once {
    #[test]
    #[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
    fn on_postgres() {
        crate::support::records::a_retried_write_leaves_its_sql_done_once(
            &crate::support::postgres(),
        );
    }
}

/// On SQLite one writer holds the database from its first statement, so writers never cross.
#[cfg(feature = "testing")]
mod writers_crossing_two_tables_both_finish {
    #[test]
    #[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
    fn on_postgres() {
        crate::support::records::writers_crossing_two_tables_both_finish(
            &crate::support::postgres(),
        );
    }
}

/// On SQLite one writer holds the database from its first statement, so writers never cross.
#[cfg(feature = "testing")]
mod a_contended_statement_let_go_still_runs_the_write_again {
    #[test]
    #[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
    fn on_postgres() {
        crate::support::records::a_contended_statement_let_go_still_runs_the_write_again(
            &crate::support::postgres(),
        );
    }
}

/// On SQLite one writer holds the database from its first statement, so writers never cross.
#[cfg(feature = "testing")]
mod a_removal_and_a_write_of_one_table_never_deadlock {
    #[test]
    #[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
    fn on_postgres() {
        crate::support::records::a_removal_and_a_write_of_one_table_never_deadlock(
            &crate::support::postgres(),
        );
    }
}
