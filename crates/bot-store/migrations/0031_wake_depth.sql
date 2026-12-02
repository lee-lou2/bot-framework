-- Raise chained automatic follow-up wake depth cap from 8 to 48 to support long-running async jobs.
alter table bot_user_schedules
    drop constraint if exists bot_user_schedules_wake_depth_check;
alter table bot_user_schedules
    add constraint bot_user_schedules_wake_depth_check check (wake_depth between 0 and 48);
