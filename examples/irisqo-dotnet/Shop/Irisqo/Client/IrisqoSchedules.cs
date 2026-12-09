using System.Net;
using Microsoft.Extensions.Http.Resilience;
using Polly;

namespace Irisqo.Client;

public static class IrisqoScheduleServiceExtensions
{
    /// <summary>Declares the schedule <paramref name="id"/> at every start:
    /// <c>AddIrisqoSchedule("cleanup", IrisqoJob.Post(url).Cron("0 3 * * *"))</c>. An unchanged declaration changes
    /// nothing; a changed one replaces the waiting run.</summary>
    public static IServiceCollection AddIrisqoSchedule(this IServiceCollection services, string id, IrisqoSchedule schedule) =>
        services.AddIrisqoSchedule(id, _ => schedule);

    /// <summary>As the other overload, the job and its rule made from the services at start (a URL, options):
    /// <c>sp => IrisqoJob.Post(…).Cron(options.Cron)</c>. The id stays in the code: a new id is a second schedule.</summary>
    public static IServiceCollection AddIrisqoSchedule(this IServiceCollection services, string id,
        Func<IServiceProvider, IrisqoSchedule> schedule)
    {
        if (services.Any(s => s.ImplementationInstance is ScheduleDeclaration d && d.Id == id))
            throw new InvalidOperationException($"Schedule '{id}' is declared twice: the second would replace the first.");
        services.AddSingleton(new ScheduleDeclaration(id, schedule));
        services.AddHostedService<IrisqoSchedulesService>(); // once, however many schedules: TryAddEnumerable inside
        return services;
    }
}

internal sealed record ScheduleDeclaration(string Id, Func<IServiceProvider, IrisqoSchedule> Schedule);

/// <summary>Declares every schedule at start: one refused (a 4xx, a bad rule) is logged and left, one not taken now
/// (down, a timeout, a 5xx) is asked again until it is declared.</summary>
internal sealed class IrisqoSchedulesService(IEnumerable<ScheduleDeclaration> schedules, IServiceScopeFactory scopes,
    ILogger<IrisqoSchedulesService> log) : BackgroundService
{
    private static readonly TimeSpan Again = TimeSpan.FromSeconds(5);
    private (string Id, IrisqoSchedule Schedule)[] _built = [];

    // built here, not in ExecuteAsync: a factory that throws (a rule missing from the options) stops the start
    public override Task StartAsync(CancellationToken cancellationToken)
    {
        using (var scope = scopes.CreateScope())
            _built = [.. schedules.Select(s => (s.Id, s.Schedule(scope.ServiceProvider)))];
        return base.StartAsync(cancellationToken);
    }

    protected override async Task ExecuteAsync(CancellationToken stoppingToken)
    {
        var pending = _built;
        while (pending.Length > 0)
        {
            var again = new List<(string Id, IrisqoSchedule Schedule)>();
            using (var scope = scopes.CreateScope())
            {
                var irisqo = scope.ServiceProvider.GetRequiredService<IrisqoClient>();
                foreach (var (id, schedule) in pending)
                {
                    try
                    {
                        await irisqo.DeclareScheduleAsync(id, schedule, stoppingToken);
                        log.LogInformation("Schedule {Id} declared", id);
                    }
                    catch (HttpRequestException e) when (e.StatusCode is { } status && !IsTransient(status))
                    {
                        log.LogError(e, "Schedule {Id} is refused by irisqo and not declared", id);
                    }
                    // the resilience handler gives up with ExecutionRejectedException: a timeout, an open circuit
                    catch (Exception e) when (e is HttpRequestException or ExecutionRejectedException && !stoppingToken.IsCancellationRequested)
                    {
                        log.LogWarning(e, "Schedule {Id} not declared yet, again in {Again}", id, Again);
                        again.Add((id, schedule));
                    }
                }
            }
            pending = [.. again];
            if (pending.Length > 0)
                await Task.Delay(Again, stoppingToken);
        }
    }

    // the rule of the resilience handler, so that what it gives up on is asked again here
    private static bool IsTransient(HttpStatusCode status) =>
        HttpClientResiliencePredicates.IsTransient(Outcome.FromResult(new HttpResponseMessage(status)));
}

