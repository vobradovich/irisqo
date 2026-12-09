using System.Net;
using System.Text;
using System.Text.Json;
using Irisqo.AspNetCore;
using Irisqo.Client;
using Irisqo.EntityFrameworkCore;
using Microsoft.EntityFrameworkCore;
using Microsoft.Extensions.DependencyInjection;

namespace Shop.Tests;

[ClassDataSource<IrisqoStack>(Shared = SharedType.PerTestSession)]
public sealed class ShopTests(IrisqoStack stack)
{
    private readonly HttpClient _shop = stack.ShopHttp;
    private readonly HttpClient _irisqo = stack.IrisqoHttp;
    // ids of deliveries the tests make by hand, far from the ids of irisqo
    private static long _ids = 1_000_000_000;

    [Test]
    public async Task AnOrderIsConfirmedAndThenItsReceiptIsWritten()
    {
        var created = await PostOrderAsync("book");
        await Assert.That(created.StatusCode).IsEqualTo(HttpStatusCode.Created);
        var order = (await created.Content.ReadFromJsonAsync<Created>())!;

        // delivered and signed by irisqo; the response of order-confirm is the request of order-receipt
        await Eventually(async () => (await GetOrderAsync(order.OrderId)).Status == "confirmed");
        await Eventually(async () => await stack.ScalarAsync("SELECT count(*) FROM receipts WHERE \"OrderId\" = $1", order.OrderId) == 1);
    }

    [Test]
    [Arguments(true)]
    [Arguments(false)]
    public async Task ATimeoutAtCommitLeavesOneOrderAndItsJob(bool beforeCommit)
    {
        var fault = beforeCommit ? stack.BeforeCommit : stack.AfterCommit;
        using var response = await PostOrderAsync(fault.Item);
        await Assert.That(response.StatusCode).IsEqualTo(HttpStatusCode.Created);
        var created = (await response.Content.ReadFromJsonAsync<Created>())!;

        await Assert.That(fault.OrderId).IsNotNull();
        if (beforeCommit)
            await Assert.That(created.OrderId).IsNotEqualTo(fault.OrderId.Value);
        else
            await Assert.That(created.OrderId).IsEqualTo(fault.OrderId.Value);
        await Assert.That(await stack.ScalarAsync("SELECT count(*) FROM orders WHERE \"Item\" = $1", fault.Item)).IsEqualTo(1);
        await Assert.That(await stack.ScalarAsync("SELECT count(*) FROM irisqo.jobs WHERE id = $1 AND key = $2",
            created.JobId, $"order-{created.OrderId}-confirm")).IsEqualTo(1);
    }

    [Test]
    public async Task ARolledBackOrderTakesItsJobWithIt()
    {
        using var scope = stack.Services.CreateScope();
        var db = scope.ServiceProvider.GetRequiredService<ShopDb>();
        var (orderId, jobId) = await db.Database.CreateExecutionStrategy().ExecuteAsync(async () =>
        {
            await using var tx = await db.Database.BeginTransactionAsync();
            var order = new Order { Item = "pen" };
            db.Orders.Add(order);
            await db.SaveChangesAsync();
            var job = IrisqoJob.Post(stack.CallbackUrl.For("/activities/order-confirm"), new OrderRef(order.Id));
            var id = await db.EnqueueIrisqoAsync(job);
            await tx.RollbackAsync();
            return (order.Id, id);
        });

        await Assert.That(await stack.ScalarAsync("SELECT count(*) FROM orders WHERE \"Id\" = $1", orderId)).IsEqualTo(0);
        await Assert.That(await stack.ScalarAsync("SELECT count(*) FROM irisqo.jobs WHERE id = $1", jobId)).IsEqualTo(0);
    }

    [Test]
    public async Task EnqueueOutsideATransactionIsRefused()
    {
        using var scope = stack.Services.CreateScope();
        var db = scope.ServiceProvider.GetRequiredService<ShopDb>();

        await Assert.That(async () => await db.EnqueueIrisqoAsync(IrisqoJob.Post("http://shop/activities/daily-report").Key("report")))
            .Throws<InvalidOperationException>();
    }

    [Test]
    public async Task ADeliveryWithoutTheSignatureOfIrisqoIsRefused()
    {
        var orderId = Interlocked.Increment(ref _ids);
        var body = Receipt(orderId);

        var unsigned = await DeliverAsync("/activities/order-receipt", orderId, body, key: null);
        var forged = await DeliverAsync("/activities/order-receipt", orderId, body, key: "whsec_" + Convert.ToBase64String(new byte[32]));

        await Assert.That(unsigned.StatusCode).IsEqualTo(HttpStatusCode.Unauthorized);
        await Assert.That(forged.StatusCode).IsEqualTo(HttpStatusCode.Unauthorized);
        await Assert.That(await stack.ScalarAsync("SELECT count(*) FROM receipts WHERE \"OrderId\" = $1", orderId)).IsEqualTo(0);
    }

    [Test]
    public async Task ARepeatedDeliveryOfOneJobRunsTheEndpointOnce()
    {
        var orderId = Interlocked.Increment(ref _ids);
        var body = Receipt(orderId);

        // a repeat is signed again, with its own time; run again, it would break the key of receipts
        var first = await DeliverAsync("/activities/order-receipt", orderId, body);
        var again = await DeliverAsync("/activities/order-receipt", orderId, body);

        await Assert.That(first.StatusCode).IsEqualTo(HttpStatusCode.NoContent);
        await Assert.That(again.StatusCode).IsEqualTo(HttpStatusCode.NoContent);
        await Assert.That(await stack.ScalarAsync("SELECT count(*) FROM receipts WHERE \"OrderId\" = $1", orderId)).IsEqualTo(1);
    }

    [Test]
    public async Task TwoDeliveriesOfOneJobAtOnceWriteOnce()
    {
        var orderId = Interlocked.Increment(ref _ids);
        var body = Receipt(orderId);

        // the second insert waits on the uncommitted key of the first, then finds it taken
        var both = await Task.WhenAll(
            DeliverAsync("/activities/order-receipt", orderId, body),
            DeliverAsync("/activities/order-receipt", orderId, body));

        await Assert.That(both.Select(r => r.StatusCode)).IsEquivalentTo([HttpStatusCode.NoContent, HttpStatusCode.NoContent]);
        await Assert.That(await stack.ScalarAsync("SELECT count(*) FROM receipts WHERE \"OrderId\" = $1", orderId)).IsEqualTo(1);
    }

    [Test]
    public async Task RemindersKeepTheLatestPlannedTimeAcrossRepeatsAndLateDeliveries()
    {
        var order = (await (await PostOrderAsync("clock")).Content.ReadFromJsonAsync<Created>())!;
        var first = Interlocked.Increment(ref _ids);
        var next = Interlocked.Increment(ref _ids);
        var at = DateTimeOffset.UnixEpoch.AddDays(1);
        var later = at.AddHours(1);

        async Task Remind(long jobId, DateTimeOffset planned)
        {
            var body = JsonSerializer.Serialize(new OrderReminder(order.OrderId, planned), JsonSerializerOptions.Web);
            using var response = await DeliverAsync("/activities/order-reminder", jobId, body);
            await Assert.That(response.StatusCode).IsEqualTo(HttpStatusCode.NoContent);
        }

        using var missingTime = await DeliverAsync("/activities/order-reminder", first, $$"""{"orderId":{{order.OrderId}}}""");
        await Assert.That(missingTime.StatusCode).IsEqualTo(HttpStatusCode.BadRequest);
        await Task.WhenAll(Remind(first, at), Remind(first, at));
        await Assert.That((await GetOrderAsync(order.OrderId)).RemindedAt).IsEqualTo(at);
        await Task.WhenAll(Remind(next, later), Remind(first, at));
        await Remind(first, at);
        await Assert.That((await GetOrderAsync(order.OrderId)).RemindedAt).IsEqualTo(later);
    }

    [Test]
    public async Task AnImmediateReminderIsDeliveredWithItsPlannedTime()
    {
        var order = (await (await PostOrderAsync("watch")).Content.ReadFromJsonAsync<Created>())!;
        var path = $"/orders/{order.OrderId}/remind";
        using var invalid = await _shop.PostAsync($"{path}?minutes=-1", null);
        await Assert.That(invalid.StatusCode).IsEqualTo(HttpStatusCode.BadRequest);

        using var response = await _shop.PostAsync($"{path}?minutes=0", null);
        await Assert.That(response.StatusCode).IsEqualTo(HttpStatusCode.Accepted);
        var job = (await response.Content.ReadFromJsonAsync<Created>())!;
        await Eventually(async () => (await GetOrderAsync(order.OrderId)).RemindedAt is not null);
        await Assert.That(await stack.ScalarAsync("""
            SELECT count(*) FROM orders o JOIN irisqo.jobs j ON j.id = $1
            WHERE o."Id" = $2 AND (convert_from(j.body, 'UTF8')::jsonb->>'at')::timestamptz
                BETWEEN o."RemindedAt" AND o."RemindedAt" + interval '1 microsecond'
            """, job.JobId, order.OrderId)).IsEqualTo(1);
    }

    [Test]
    public async Task ARepeatOfAReportRunWritesNoSecondReportAndANewRunDoes()
    {
        var run = Interlocked.Increment(ref _ids);
        var next = Interlocked.Increment(ref _ids);

        // a run is a job: a repeat has its id, Run Now or a Clone a new one
        await Assert.That((await DeliverAsync("/activities/daily-report", run, "")).StatusCode).IsEqualTo(HttpStatusCode.NoContent);
        await Assert.That((await DeliverAsync("/activities/daily-report", run, "")).StatusCode).IsEqualTo(HttpStatusCode.NoContent);
        await Assert.That((await DeliverAsync("/activities/daily-report", next, "")).StatusCode).IsEqualTo(HttpStatusCode.NoContent);

        await Assert.That(await stack.ScalarAsync("SELECT count(*) FROM reports WHERE \"JobId\" = $1", run)).IsEqualTo(1);
        await Assert.That(await stack.ScalarAsync("SELECT count(*) FROM reports WHERE \"JobId\" = $1", next)).IsEqualTo(1);
    }

    [Test]
    public async Task ASaveThatFailsForAnotherReasonIsAFailureNotARepeat()
    {
        var orderId = Interlocked.Increment(ref _ids);

        // NOT NULL, not the key of receipts: a failure irisqo retries, not a repeat
        var failed = await DeliverAsync("/activities/order-receipt", orderId, $$"""{"orderId":{{orderId}},"item":null}""");
        var fixedOne = await DeliverAsync("/activities/order-receipt", orderId, Receipt(orderId));

        await Assert.That(failed.StatusCode).IsEqualTo(HttpStatusCode.InternalServerError);
        await Assert.That(fixedOne.StatusCode).IsEqualTo(HttpStatusCode.NoContent);
        await Assert.That(await stack.ScalarAsync("SELECT count(*) FROM receipts WHERE \"OrderId\" = $1", orderId)).IsEqualTo(1);
    }

    [Test]
    public async Task AnIdempotentEndpointRunsEveryDelivery()
    {
        var jobId = Interlocked.Increment(ref _ids);
        var orderId = await stack.ScalarAsync("INSERT INTO orders (\"Item\", \"Status\") VALUES ('mug', 'pending') RETURNING \"Id\"");
        var body = $$"""{"orderId":{{orderId}}}""";

        var first = await DeliverAsync("/activities/order-confirm", jobId, body);
        var again = await DeliverAsync("/activities/order-confirm", jobId, body);

        await Assert.That(first.StatusCode).IsEqualTo(HttpStatusCode.OK);
        await Assert.That(again.StatusCode).IsEqualTo(HttpStatusCode.OK);
        // both runs answer in full: a relay of the repeat sends on the same result
        var expected = new OrderConfirmed(orderId, "mug");
        await Assert.That(await first.Content.ReadFromJsonAsync<OrderConfirmed>()).IsEqualTo(expected);
        await Assert.That(await again.Content.ReadFromJsonAsync<OrderConfirmed>()).IsEqualTo(expected);
    }

    [Test]
    public async Task AWaitingJobIsCancelledOnceAndItsWebhookReportsIt()
    {
        var order = (await (await PostOrderAsync("lamp")).Content.ReadFromJsonAsync<Created>())!;
        var reminder = await _shop.PostAsync($"/orders/{order.OrderId}/remind?minutes=60", null);
        var jobId = (await reminder.Content.ReadFromJsonAsync<Created>())!.JobId;

        await Assert.That((await _shop.DeleteAsync($"/orders/{order.OrderId}/reminders/{jobId}")).StatusCode).IsEqualTo(HttpStatusCode.NoContent);
        await Assert.That((await _shop.DeleteAsync($"/orders/{order.OrderId}/reminders/{jobId}")).StatusCode).IsEqualTo(HttpStatusCode.Conflict);
        // asked again after the cancel: a new reminder, not the cancelled one
        var again = await _shop.PostAsync($"/orders/{order.OrderId}/remind?minutes=60", null);
        await Assert.That((await again.Content.ReadFromJsonAsync<Created>())!.JobId).IsNotEqualTo(jobId);
        // signed with the webhook-* names of Standard Webhooks
        await Eventually(async () => await stack.ScalarAsync(
            "SELECT count(*) FROM job_events WHERE \"JobId\" = $1 AND \"Type\" = 'irisqo.job.cancelled'", jobId) == 1);
    }

    [Test]
    public async Task TheRawResultIsTheResponseOfTheTargetAndNullBeforeThereIsOne()
    {
        using var scope = stack.Services.CreateScope();
        var irisqo = scope.ServiceProvider.GetRequiredService<IrisqoClient>();
        var order = (await (await PostOrderAsync("vase")).Content.ReadFromJsonAsync<Created>())!;
        var reminder = (await (await _shop.PostAsync($"/orders/{order.OrderId}/remind?minutes=60", null)).Content.ReadFromJsonAsync<Created>())!;

        await Assert.That(await irisqo.GetResultRawAsync(reminder.JobId)).IsNull();

        await Eventually(async () => (await GetOrderAsync(order.OrderId)).Status == "confirmed");
        await Eventually(async () =>
        {
            using var r = await irisqo.GetResultRawAsync(order.JobId);
            return r is not null;
        });
        await using var result = (await irisqo.GetResultRawAsync(order.JobId))!;
        await Assert.That(result.Status).IsEqualTo(HttpStatusCode.OK);
        await Assert.That(result.Attempt).IsEqualTo(0);
        await Assert.That(result.Headers.ContentType!.MediaType).IsEqualTo("application/json");
        var confirmed = await JsonSerializer.DeserializeAsync<OrderConfirmed>(result.Body, JsonSerializerOptions.Web);
        await Assert.That(confirmed).IsEqualTo(new OrderConfirmed(order.OrderId, "vase"));
    }

    [Test]
    public async Task OnlyAReminderOfTheOrderIsCancelledThroughIt()
    {
        var order = (await (await PostOrderAsync("chair")).Content.ReadFromJsonAsync<Created>())!;
        var other = (await (await PostOrderAsync("table")).Content.ReadFromJsonAsync<Created>())!;
        var reminder = (await (await _shop.PostAsync($"/orders/{other.OrderId}/remind?minutes=60", null)).Content.ReadFromJsonAsync<Created>())!;

        // not a reminder: the confirm job of the order; a reminder, but of another order; a job irisqo does not have
        await Assert.That((await _shop.DeleteAsync($"/orders/{order.OrderId}/reminders/{order.JobId}")).StatusCode).IsEqualTo(HttpStatusCode.NotFound);
        await Assert.That((await _shop.DeleteAsync($"/orders/{order.OrderId}/reminders/{reminder.JobId}")).StatusCode).IsEqualTo(HttpStatusCode.NotFound);
        await Assert.That((await _shop.DeleteAsync($"/orders/{order.OrderId}/reminders/{long.MaxValue}")).StatusCode).IsEqualTo(HttpStatusCode.NotFound);
        await Assert.That((await _shop.PostAsync("/orders/999999999/remind", null)).StatusCode).IsEqualTo(HttpStatusCode.NotFound);
        await Assert.That((await _shop.DeleteAsync($"/orders/{other.OrderId}/reminders/{reminder.JobId}")).StatusCode).IsEqualTo(HttpStatusCode.NoContent);
    }

    [Test]
    public async Task TheDailyReportScheduleIsDeclaredWhenTheServiceStarts()
    {
        await Eventually(async () => (await _irisqo.GetAsync("/api/v1/schedules/daily-report")).StatusCode == HttpStatusCode.OK);

        var schedule = await _irisqo.GetStringAsync("/api/v1/schedules/daily-report");
        await Assert.That(schedule).Contains("0 6 * * *");
        await Assert.That(schedule).Contains("Europe/Berlin");
    }

    [Test]
    public async Task AScheduleCallsTheDailyReportEndpoint()
    {
        using var scope = stack.Services.CreateScope();
        var irisqo = scope.ServiceProvider.GetRequiredService<IrisqoClient>();
        // a report with the time of its rule (Irisqo-Scheduled-At): the other tests deliver by hand, without one
        const string scheduled = "SELECT count(*) FROM reports WHERE \"For\" IS NOT NULL";
        var before = await stack.ScalarAsync(scheduled);

        // the schedule of the service runs at 6:00; this one, with seconds first, every second
        await irisqo.DeclareScheduleAsync("report-every-second", IrisqoJob.Post(stack.CallbackUrl.For("/activities/daily-report")).Cron("* * * * * *"));
        try
        {
            await Eventually(async () => await stack.ScalarAsync(scheduled) > before);
        }
        finally
        {
            await irisqo.DeleteScheduleAsync("report-every-second");
        }
    }

    private static string Receipt(long orderId) => $$"""{"orderId":{{orderId}},"item":"cup"}""";

    /// <summary>One delivery as irisqo makes it: signed with <paramref name="key"/> (none: unsigned) at the time of sending.</summary>
    private Task<HttpResponseMessage> DeliverAsync(string path, long jobId, string body, string? key = IrisqoStack.SigningKey)
    {
        var timestamp = DateTimeOffset.UtcNow.ToUnixTimeSeconds().ToString();
        var request = new HttpRequestMessage(HttpMethod.Post, path)
        {
            Content = new StringContent(body, Encoding.UTF8, "application/json"),
        };
        request.Headers.Add("Irisqo-Job-Id", jobId.ToString());
        request.Headers.Add("Irisqo-Timestamp", timestamp);
        if (key is not null)
            request.Headers.Add("Irisqo-Signature",
                IrisqoSignature.Sign(IrisqoSignature.ParseKey(key), jobId.ToString(), timestamp, Encoding.UTF8.GetBytes(body)));
        return _shop.SendAsync(request);
    }

    private Task<HttpResponseMessage> PostOrderAsync(string item) =>
        _shop.PostAsJsonAsync("/orders", new NewOrder(item));

    private async Task<Order> GetOrderAsync(long id) => (await _shop.GetFromJsonAsync<Order>($"/orders/{id}"))!;

    private static async Task Eventually(Func<Task<bool>> condition, int seconds = 30)
    {
        var deadline = DateTime.UtcNow.AddSeconds(seconds);
        while (!await condition())
        {
            if (DateTime.UtcNow > deadline)
                throw new TimeoutException($"Not true within {seconds} s.");
            await Task.Delay(200);
        }
    }

    private sealed record Created(long OrderId, long JobId);
}
