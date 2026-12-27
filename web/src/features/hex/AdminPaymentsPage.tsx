import PaymentAdminPage from "@/pages/PaymentAdmin";
import { HexStage } from "./HexStage";

export function AdminPaymentsPage() {
  return (
    <div className="lux-admin-page">
      <header className="lux-admin-page-heading">
        <div>
          <h1>支付与积分</h1>
          <p>管理会员套餐商品、现金订单、积分商城、口令红包与支付通道。</p>
        </div>
      </header>

      <HexStage variant="grouped">
        <PaymentAdminPage embedded />
      </HexStage>
    </div>
  );
}
