using System.Security.Claims;
using Irisqo.AspNetCore;
using Irisqo.Client;
using Irisqo.EntityFrameworkCore;
using Microsoft.EntityFrameworkCore;
using Shop;

var builder = WebApplication.CreateBuilder(args);

// safe: no transaction is opened outside the strategy (POST /orders runs in it)
builder.Services.AddDbContext<ShopDb>(o => o.UseNpgsql(builder.Configuration.GetConnectionString("Shop"), npgsql => npgsql.EnableRetryOnFailure()));
var shop = new ShopUrl(builder.Configuration["Shop:Url"]
    ?? throw new InvalidOperationException("Shop:Url is not set: irisqo calls this service there."));

var irisqoConfig = builder.Configuration.GetSection("Irisqo");
builder.Services.AddIrisqoClient(irisqoConfig);
builder.Services.AddAuthentication().AddIrisqo(irisqoConfig);
builder.Services.AddAuthorization();
builder.Services.AddIrisqoSchedule("daily-report",
    IrisqoJob.Post(shop.For("/activities/daily-report"))
        .Retry(IrisqoRetry.Exponential(5, 60))
        .Cron("0 6 * * *").TimeZone("Europe/Berlin"));

var app = builder.Build();

using (var scope = app.Services.CreateScope())
    await scope.ServiceProvider.GetRequiredService<ShopDb>().Database.ExecuteSqlRawAsync(ShopDb.Schema);

app.UseAuthentication();
app.UseAuthorization();

// The order and its job are one transaction, retried as a whole: the job exists only if the order does.
app.MapPost("/orders", async (NewOrder input, ShopDb db, CancellationToken ct) =>
{
    long orderId = 0;
    var jobId = await db.Database.CreateExecutionStrategy().ExecuteInTransactionAsync(async token =>
    {
        db.ChangeTracker.Clear();
        var order = new Order { Item = input.Item };
        db.Orders.Add(order);
        await db.SaveChangesAsync(token);
        orderId = order.Id;

        var confirm = IrisqoJob.Post(shop.For("/activities/order-confirm"), new OrderRef(orderId))
            .Key($"order-{orderId}-confirm")
            .Retry(IrisqoRetry.Exponential(10, 15, 3600))
            .Timeout(TimeSpan.FromSeconds(30))
            // the response of order-confirm is the request of order-receipt
            .Callback(IrisqoCallback.Relay(shop.For("/activities/order-receipt")));
        return await db.EnqueueIrisqoAsync(confirm, token);
    },
    // If the commit reply was lost, the order in Postgres proves that its job was committed too.
    verifySucceeded: token => db.Orders.AnyAsync(o => o.Id == orderId, token),
    cancellationToken: ct);

    return Results.Created($"/orders/{orderId}", new { orderId, jobId });
});

// Over HTTP, outside a transaction: a reminder later, its outcome reported to the webhook.
app.MapPost("/orders/{id:long}/remind", async (long id, int? minutes, ShopDb db, TimeProvider time, IrisqoClient irisqo, CancellationToken ct) =>
{
    if (minutes < 0)
        return Results.BadRequest(new { detail = "Minutes must be non-negative." });
    if (!await db.Orders.AnyAsync(o => o.Id == id, ct))
        return Results.NotFound();
    var at = time.GetUtcNow().AddMinutes(minutes ?? 60);
    var reminder = IrisqoJob.Post(shop.For("/activities/order-reminder"), new OrderReminder(id, at))
        // one per request: its retries share the key, a request after a cancel makes a new reminder
        .Key($"{ReminderKey(id)}{Guid.NewGuid():N}")
        .At(at)
        .Retry(IrisqoRetry.Fixed(3, 30))
        // a reminder sent is the usual case: only one that did not go out is reported
        .Callback(IrisqoCallback.Webhook(shop.For("/webhooks/irisqo")) with
        {
            Types = [IrisqoCallbackType.Failed, IrisqoCallbackType.Cancelled]
        });
    var job = await irisqo.EnqueueAsync(reminder, ct);
    return Results.Accepted($"/orders/{id}/reminders/{job.Id}", new { jobId = job.Id });
});

// Only a reminder of this order: the token of the shop could cancel any job of irisqo, of any service.
app.MapDelete("/orders/{id:long}/reminders/{jobId:long}", async (long id, long jobId, IrisqoClient irisqo) =>
{
    if (await irisqo.GetJobAsync(jobId) is not { Key: { } key } || !key.StartsWith(ReminderKey(id), StringComparison.Ordinal))
        return Results.NotFound();
    return await irisqo.CancelAsync(jobId) ? Results.NoContent() : Results.Conflict(new { detail = "The reminder is running or done." });
});

app.MapGet("/orders", (ShopDb db) => db.Orders.AsNoTracking().OrderBy(o => o.Id).ToListAsync());
app.MapGet("/orders/{id:long}", async (long id, ShopDb db) =>
    await db.Orders.AsNoTracking().FirstOrDefaultAsync(o => o.Id == id) is { } order ? Results.Ok(order) : Results.NotFound());
app.MapGet("/reports", (ShopDb db) => db.Reports.AsNoTracking().OrderBy(r => r.Id).ToListAsync());

// What irisqo calls, at least once: each endpoint is idempotent by itself or writes under a unique key.

var activities = app.MapGroup("/activities").RequireIrisqo();

// idempotent: a second run confirms a confirmed order

activities.MapPost("/order-confirm", async (OrderRef input, ShopDb db, CancellationToken ct) =>
{
    if (await db.Orders.FindAsync([input.OrderId], ct) is not { } order)
        return Results.UnprocessableEntity(new { detail = $"Order {input.OrderId} does not exist." });
    order.Status = "confirmed";
    await db.SaveChangesAsync(ct);
    return Results.Ok(new OrderConfirmed(order.Id, order.Item));
});

// not idempotent: the key is the order, one receipt each
activities.MapPost("/order-receipt", async (OrderConfirmed input, ShopDb db, CancellationToken ct) =>
{
    db.Receipts.Add(new Receipt { OrderId = input.OrderId, Item = input.Item });
    await db.SaveChangesOnceAsync(ShopDb.ReceiptKey, ct);
    return Results.NoContent();
});

// Keep the latest planned time. A repeat or a late delivery of an earlier reminder changes nothing.
activities.MapPost("/order-reminder", async (OrderReminder input, ShopDb db, CancellationToken ct) =>
{
    await db.Orders
        .Where(o => o.Id == input.OrderId && (o.RemindedAt == null || o.RemindedAt < input.At))
        .ExecuteUpdateAsync(setters => setters.SetProperty(o => o.RemindedAt, input.At), ct);
    return Results.NoContent();
});

// not idempotent: the key is the job of the run; a new job (Run Now, Clone) is a new report
activities.MapPost("/daily-report", async (IrisqoDelivery delivery, ShopDb db, TimeProvider time, CancellationToken ct) =>
{
    db.Reports.Add(new Report
    {
        JobId = delivery.JobId,
        // the 6:00 report of a run late after downtime still says 6:00
        For = delivery.ScheduledFor,
        At = time.GetUtcNow(),
        Orders = await db.Orders.CountAsync(ct),
        Confirmed = await db.Orders.CountAsync(o => o.Status == "confirmed", ct),
    });
    await db.SaveChangesOnceAsync(ShopDb.ReportKey, ct);
    return Results.NoContent();
});

// the key is webhook-id, one event each
app.MapPost("/webhooks/irisqo", async (IrisqoWebhook hook, ClaimsPrincipal user, ShopDb db, CancellationToken ct) =>
{
    db.JobEvents.Add(new JobEvent { WebhookId = user.IrisqoDeliveryId()!, JobId = hook.Data.Job.Id, Type = hook.Type });
    await db.SaveChangesOnceAsync(ShopDb.JobEventKey, ct);
    return Results.NoContent();
}).RequireIrisqo();

app.Run();

static string ReminderKey(long orderId) => $"order-{orderId}-remind-";
