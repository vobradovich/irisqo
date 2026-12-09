using System.Globalization;

namespace Irisqo.AspNetCore;

/// <summary>
/// A delivery of a job, as a parameter of an endpoint behind <c>RequireIrisqo</c>. Only <see cref="JobId"/> is
/// signed; the rest are headers anyone on the way may change: for logs and decisions, not for trust.
/// </summary>
/// <param name="JobId"><c>Irisqo-Job-Id</c>, the same on every attempt: the key to drop a repeat of the delivery.</param>
/// <param name="Attempt"><c>Irisqo-Attempt</c>, from 0.</param>
/// <param name="Key"><c>Irisqo-Job-Key</c>, the key the job was queued with (an ASCII one).</param>
/// <param name="ScheduleId"><c>Irisqo-Schedule-Id</c> of a schedule run.</param>
/// <param name="ScheduledFor"><c>Irisqo-Scheduled-At</c>: the time of a schedule run by its rule, not of its start.</param>
public sealed record IrisqoDelivery(long JobId, int Attempt, string? Key, string? ScheduleId, DateTimeOffset? ScheduledFor)
{
    private static readonly long MaxUnixSeconds = DateTimeOffset.MaxValue.ToUnixTimeSeconds();

    /// <summary>Null, and so a 400, on a request the scheme <c>Irisqo</c> did not authenticate, and on a webhook.</summary>
    public static ValueTask<IrisqoDelivery?> BindAsync(HttpContext context)
    {
        // the claim of the scheme, not a header; a job's id is a number, a webhook's is cb_ and a ULID
        if (!long.TryParse(context.User.IrisqoDeliveryId(), NumberStyles.None, CultureInfo.InvariantCulture, out var id))
            return ValueTask.FromResult<IrisqoDelivery?>(null);
        var headers = context.Request.Headers;
        return ValueTask.FromResult<IrisqoDelivery?>(new IrisqoDelivery(
            id,
            int.TryParse(headers["Irisqo-Attempt"], NumberStyles.None, CultureInfo.InvariantCulture, out var attempt) ? attempt : 0,
            NullIfEmpty(headers["Irisqo-Job-Key"]),
            NullIfEmpty(headers["Irisqo-Schedule-Id"]),
            // unsigned: a value past the calendar is absent, not a 500
            long.TryParse(headers["Irisqo-Scheduled-At"], NumberStyles.None, CultureInfo.InvariantCulture, out var at) && at <= MaxUnixSeconds
                ? DateTimeOffset.FromUnixTimeSeconds(at)
                : null));
    }

    private static string? NullIfEmpty(string? value) => string.IsNullOrEmpty(value) ? null : value;
}
