/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

// https://wicg.github.io/scheduling-apis/#sec-scheduler
enum TaskPriority { "user-blocking", "user-visible", "background" };

dictionary SchedulerPostTaskOptions {
    AbortSignal signal;
    TaskPriority priority;
    [EnforceRange] unsigned long long delay = 0;
};

callback SchedulerPostTaskCallback = any ();

[Exposed=(Window,Worker)]
interface Scheduler {
    Promise<any> postTask(SchedulerPostTaskCallback callback,
                          optional SchedulerPostTaskOptions options = {});
};
