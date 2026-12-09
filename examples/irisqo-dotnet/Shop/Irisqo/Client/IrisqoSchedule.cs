using System.Text.Json;
using System.Text.Json.Nodes;

namespace Irisqo.Client;

/// <summary>A job repeated by a rule, as <c>PUT /api/v1/schedules/{id}</c> takes it:
/// <c>IrisqoJob.Post(url).Retry(…).Cron("0 6 * * *").TimeZone("Europe/Berlin")</c>.</summary>
public sealed record IrisqoSchedule(IrisqoJob Job)
{
    /// <summary>5 fields (<c>minute hour day month weekday</c>), or 6 with seconds first.</summary>
    public string? Cron { get; init; }
    /// <summary>Seconds between runs.</summary>
    public int? Interval { get; init; }
    /// <summary>An IANA zone (<c>Europe/Berlin</c>); UTC when absent.</summary>
    public string? TimeZone { get; init; }
    public DateTimeOffset? Until { get; init; }

    /// <summary>The fields of the job and the rule beside them.</summary>
    internal JsonObject ToJson()
    {
        var body = JsonSerializer.SerializeToNode(Job, IrisqoJson.Options)!.AsObject();
        if (Cron is not null)
            body["cron"] = Cron;
        if (Interval is { } interval)
            body["interval"] = interval;
        if (TimeZone is not null)
            body["tz"] = TimeZone;
        if (Until is { } until)
            body["until"] = until;
        return body;
    }
}

/// <summary>Each method returns a new schedule. Keep the result to apply the change.</summary>
public static class IrisqoScheduleExtensions
{
    /// <summary>The clock the rule runs by, an IANA zone (<c>Europe/Berlin</c>); UTC when absent.</summary>
    public static IrisqoSchedule TimeZone(this IrisqoSchedule schedule, string timeZone)
    {
        ArgumentException.ThrowIfNullOrWhiteSpace(timeZone); // a zone missing from the options is no silent UTC
        return schedule with { TimeZone = timeZone };
    }

    /// <summary>No run after <paramref name="until"/>.</summary>
    public static IrisqoSchedule Until(this IrisqoSchedule schedule, DateTimeOffset until) => schedule with { Until = until };
}
